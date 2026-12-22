//! Official ConfigAbility Task Executor & BattleWorld Host (Phase 2 Part 2).
//!
//! Integrates `Entity`, `StatusManager`, `ModifierEngine`, `SkillPointManager`,
//! `ActionScheduler`, `TargetAlias`, `Predicate`, and `DamageCalculator` into a
//! single zero-GIL Rust execution engine.

use crate::damage::{CritMode, DamageBreakdown};
use crate::entity::Entity;
use crate::expr::dotnet_hash;
use crate::priority_table::{ActionKind, ActionScheduleCategory};
use crate::scheduler::ActionScheduler;
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::ir::{parse_hash_from_value, CompiledAbilityBundle};
use crate::vm::modifier_engine::{is_max_hp_affecting_prop, ModifierEngine};
use crate::vm::predicates::{compare_values, eval_predicate, normalize_element, str_val, PredicateWorld};
use crate::vm::target_alias::{
    resolve_target_type, ExecutionContext, TargetEntityView, TargetWorld,
};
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
    pub pending_use_skill_one_more: FxHashMap<String, Vec<String>>,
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
    pub current_turn_id: i64,
    pub current_skill_name: String,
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
    pub hit_damage_split_stack: Vec<(f64, Vec<(Vec<String>, f64)>)>,
    pub in_elation_time: bool,
    pub elation_points: f64,
    pub elation_time_override_points: f64,
    pub elation_time_custom_tag: String,
    pub elation_time_units: Vec<String>,
    pub entity_elation_skills: FxHashMap<String, Vec<ElationSkillSpec>>,
    pub entity_skill_lists: FxHashMap<String, Vec<(String, String)>>,
    pub entity_hold_turn_skills: FxHashMap<String, FxHashSet<String>>,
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
    pub pending_deathrattle_together: i32,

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
    pub merged_attack_scope_active: bool,
    pub regard_as_attack_types: FxHashMap<(String, String, String), String>,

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
    pub relation_groups: FxHashMap<String, FxHashMap<String, String>>,
    pub entity_boost_points: FxHashMap<String, f64>,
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
            current_turn_id: 0,
            current_skill_name: String::new(),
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
            hit_damage_split_stack: Vec::new(),
            in_elation_time: false,
            elation_points: 0.0,
            elation_time_override_points: 0.0,
            elation_time_custom_tag: String::new(),
            elation_time_units: Vec::new(),
            entity_elation_skills: FxHashMap::default(),
            entity_skill_lists: FxHashMap::default(),
            entity_hold_turn_skills: FxHashMap::default(),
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
            pending_deathrattle_together: 0,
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
            merged_attack_scope_active: false,
            regard_as_attack_types: FxHashMap::default(),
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
            relation_groups: FxHashMap::default(),
            entity_boost_points: FxHashMap::default(),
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
        let main_cur = self.get_entity(main_id).map(|e| e.current_hp).unwrap_or(0.0);
        let hp_ratio = (main_cur / main_max).max(0.0);
        for sid in sub_ids {
            if sid == main_id {
                continue;
            }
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
        self.propagate_hp_shared_group_with_floor(target_id, loss, attacker_id, false)
    }

    pub fn propagate_hp_shared_group_with_floor(
        &mut self,
        target_id: &str,
        loss: f64,
        attacker_id: &str,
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
        let mut became_dead = false;
        let mut limbo_triggered = false;
        let mut actual_shared = 0.0;
        if let Some(main_ent) = self.get_entity_mut(&main_id) {
            if main_ent.current_hp <= 0.0 {
                return Ok(0.0);
            }
            let was_alive = main_ent.current_hp > 0.0;
            let old_hp = main_ent.current_hp;
            let mut phase_floor = if is_nonlethal { old_hp.min(1.0) } else { 0.0 };
            if !is_nonlethal
                && main_ent.is_enemy
                && !main_ent.is_infinite_hp
                && old_hp > 0.0
                && old_hp - loss <= 0.0
                && main_ent.monster_phase.max(1) < main_ent.max_phase.max(1)
            {
                phase_floor = 1.0;
                main_ent.vm_limbo_pending = true;
                limbo_triggered = true;
            }
            let floor = main_ent.min_locked_hp_floor().max(phase_floor);
            main_ent.current_hp = (old_hp - loss).max(floor);
            actual_shared = (old_hp - main_ent.current_hp).max(0.0);
            if was_alive && main_ent.current_hp <= 0.0 && !main_ent.is_infinite_hp {
                became_dead = true;
            }
        }
        self.sync_hp_shared_subtargets(&main_id);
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


    /// Execute a compiled `ConfigAbility` (`OnAdd` / `OnStart`) by name.
    pub fn execute_ability(
        &mut self,
        ability_name: &str,
        mut ctx: ExecutionContext,
        phase: &str,
    ) -> Result<(), String> {
        ctx.ability_name = ability_name.to_string();
        let (
            on_add_tasks,
            on_start_tasks,
            on_insert_abort_tasks,
            c_on_add,
            c_on_start,
            c_on_insert_abort,
            use_skill_targets,
            def_dyns,
        ) = {
            let Some(ab) = self.bundle.abilities.get(ability_name) else {
                return Ok(());
            };
            (
                ab.on_add.clone(),
                ab.on_start.clone(),
                ab.on_insert_abort.clone(),
                ab.compiled_on_add.clone(),
                ab.compiled_on_start.clone(),
                ab.compiled_on_insert_abort.clone(),
                ab.target_info_type == "SkillTargetEntityList",
                ab.default_dynamic_floats.clone(),
            )
        };
        for (dh, dv) in def_dyns {
            ctx.local_dynamics.entry(dh).or_insert(dv);
        }
        if use_skill_targets && !ctx.skill_target_ids.is_empty() {
            ctx.ability_target_ids = ctx.skill_target_ids.clone();
        }
        let is_top_level = self.attack_scope_depth == 0;
        self.attack_scope_depth += 1;
        if is_top_level && !self.merged_attack_scope_active {
            self.attack_seq += 1;
            self.prepare_attack_fired.clear();
            self.before_being_attacked_fired.clear();
            self.attack_blocked_targets.clear();
            self.attack_targets_by_attacker.clear();
            self.pending_after_attack = None;
        }
        let use_raw = self.oracle.v2_modifier_oracle_enabled;
        let add_key = (ctx.caster_id.clone(), ability_name.to_string());
        let res = if phase == "OnAdd" {
            if !c_on_add.is_empty() && self.added_abilities.insert(add_key) {
                if use_raw && on_add_tasks.len() >= 2 {
                    self.execute_tasks(&on_add_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_add, &mut ctx)
                }
            } else {
                Ok(())
            }
        } else if phase == "OnInsertAbort" {
            if !c_on_insert_abort.is_empty() {
                if use_raw && on_insert_abort_tasks.len() >= 2 {
                    self.execute_tasks(&on_insert_abort_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_insert_abort, &mut ctx)
                }
            } else {
                Ok(())
            }
        } else {
            let r1 = if !c_on_add.is_empty() && self.added_abilities.insert(add_key) {
                if use_raw && on_add_tasks.len() >= 2 {
                    self.execute_tasks(&on_add_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_add, &mut ctx)
                }
            } else {
                Ok(())
            };
            if r1.is_ok() && !c_on_start.is_empty() {
                if use_raw && on_start_tasks.len() >= 2 {
                    self.execute_tasks(&on_start_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_start, &mut ctx)
                }
            } else {
                r1
            }
        };
        self.attack_scope_depth = self.attack_scope_depth.saturating_sub(1);
        if is_top_level && res.is_ok() {
            if !self.merged_attack_scope_active {
                self.settle_attack_boundary()?;
            } else if !self.pending_dying_entities.is_empty() {
                let batch = std::mem::take(&mut self.pending_dying_entities);
                for item in batch {
                    if !self.pending_skip_dead_enemies.iter().any(|x| x.0 == item.0) {
                        self.pending_skip_dead_enemies.push(item);
                    }
                }
            }
        }
        res
    }

    /// Flush deferred post-attack lifecycle hooks (`OnAfterAttack` / `OnAfterBeingAttacked` / `End`).
    pub fn settle_attack_boundary(&mut self) -> Result<(), String> {
        if self.attack_scope_depth == 0 && !self.pending_skip_dead_enemies.is_empty() {
            let skip_batch = std::mem::take(&mut self.pending_skip_dead_enemies);
            let cur_batch = std::mem::take(&mut self.pending_dying_entities);
            let mut merged: Vec<(String, String)> = Vec::with_capacity(skip_batch.len() + cur_batch.len());
            for item in skip_batch.into_iter().chain(cur_batch) {
                if !merged.iter().any(|x| x.0 == item.0) {
                    merged.push(item);
                }
            }
            self.pending_dying_entities = merged;
        }
        let Some(pending) = self.pending_after_attack.take() else {
            if !self.pending_dying_entities.is_empty() {
                let mut finalized_dead: Vec<String> = Vec::new();
                self.drain_dying_entities(&mut finalized_dead)?;
                for dead_tid in finalized_dead {
                    let still_dead = self
                        .get_entity(&dead_tid)
                        .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
                    if still_dead {
                        let is_memosprite = self.get_entity(&dead_tid).is_some_and(|e| e.is_memosprite);
                        self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
                        if is_memosprite && self.current_turn_entity.as_deref() == Some(dead_tid.as_str()) {
                            self.current_turn_entity = None;
                        }
                    }
                }
            }
            self.flush_pending_limbo()?;
            return Ok(());
        };
        let prev_in_after = self.in_after_attack;
        self.in_after_attack = true;
        let mut after_ctx = ExecutionContext::new(&pending.attacker_id, &pending.ability_name);
        after_ctx.attack_target_ids = pending.target_ids.clone();
        after_ctx.ability_target_ids = pending.target_ids.clone();
        after_ctx.current_attack_type = pending.attack_type.clone();
        after_ctx.current_skill_type = pending.skill_type.clone();
        let mut final_dd = pending.base_ddata;
        final_dd.insert("FinalDamage".to_string(), pending.total_damage);
        final_dd.insert("Result_FinalDamageBase".to_string(), pending.total_damage);
        after_ctx.damage_data = Some(final_dd);

        let mut res = self.dispatch_event("OnAfterAttack", Some(&pending.attacker_id), &mut after_ctx);
        if res.is_ok() {
            res = self.dispatch_event_with_p1(
                "OnListenAfterAttack",
                None,
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        for tid in &pending.target_ids {
            if res.is_err() {
                break;
            }
            res = self.dispatch_event_with_p1(
                "OnAfterBeingAttacked",
                Some(tid),
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        let mut finalized_dead: Vec<String> = Vec::new();
        if res.is_ok() {
            res = self.drain_dying_entities(&mut finalized_dead);
        }
        if res.is_ok() {
            res = self.flush_pending_limbo();
        }
        for tid in &pending.target_ids {
            if res.is_err() {
                break;
            }
            res = self.dispatch_event_with_p1(
                "OnAfterBeingAttackedEnd",
                Some(tid),
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        if res.is_ok() {
            res = self.dispatch_event_with_p1(
                "OnListenAfterAttackEnd",
                None,
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        if res.is_ok() {
            res = self.drain_dying_entities(&mut finalized_dead);
        }
        if res.is_ok() {
            res = self.flush_pending_limbo();
        }
        if res.is_ok() {
            for dead_tid in finalized_dead {
                let still_dead = self
                    .get_entity(&dead_tid)
                    .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
                if still_dead {
                    let is_memosprite = self.get_entity(&dead_tid).is_some_and(|e| e.is_memosprite);
                    self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
                    if is_memosprite && self.current_turn_entity.as_deref() == Some(dead_tid.as_str()) {
                        self.current_turn_entity = None;
                    }
                }
            }
        }
        self.in_after_attack = prev_in_after;
        res
    }


    /// Dispatch a modifier lifecycle or combat event in exact official priority order.
    pub fn dispatch_event(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.dispatch_event_ex(event_name, owner_id, None, ctx)
    }

    #[inline]
    pub(crate) fn dispatch_event_with_p1(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        ctx: &mut ExecutionContext,
        p1: Option<String>,
    ) -> Result<(), String> {
        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, p1);
        let res = self.dispatch_event(event_name, owner_id, ctx);
        ctx.param_entity_id = prev_p1;
        res
    }

    #[inline]
    pub(crate) fn dispatch_event_with_p12(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        ctx: &mut ExecutionContext,
        p1: Option<String>,
        p2: Option<String>,
    ) -> Result<(), String> {
        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, p1);
        let prev_p2 = std::mem::replace(&mut ctx.param_entity2_id, p2);
        let res = self.dispatch_event(event_name, owner_id, ctx);
        ctx.param_entity_id = prev_p1;
        ctx.param_entity2_id = prev_p2;
        res
    }

    pub fn dispatch_event_ex(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        exclude_uid: Option<u64>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        if !self.modifier_engine.has_event_listeners(event_name, owner_id) {
            if event_name == "OnEndBreak" {
                if let Some(oid) = owner_id {
                    if let Some(eb_ent) = self.get_entity_mut(oid) {
                        if !eb_ent.is_broken {
                            eb_ent.red_stance_active = false;
                            eb_ent.current_red_stance = 0.0;
                            eb_ent.red_stance_count = if eb_ent.max_red_stance > 0.0 {
                                eb_ent.base_red_stance_count.max(0)
                            } else {
                                0
                            };
                        }
                    }
                }
            }
            return Ok(());
        }
        self.sync_views_fast();
        let entity_positions: Option<FxHashMap<String, usize>> = if event_name == "OnEnterBattle" {
            Some(
                self.entities
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (e.name.clone(), i))
                    .collect(),
            )
        } else {
            None
        };
        let propagate_newly_added = matches!(
            event_name,
            "OnBeforeHitAll" | "OnBeforeBeingHitAll" | "OnBeforeHit" | "OnBeforeBeingHit"
        );
        let mod_lifecycle_event_tag: Option<u8> = match event_name {
            "OnListenModifierAdd" => Some(0),
            "OnListenModifierOnStack" => Some(1),
            "OnListenModifierRemove" => Some(2),
            "OnModifierAdd" => Some(3),
            "OnModifierOnStack" => Some(4),
            "OnModifierRemove" => Some(5),
            "OnAddModifierSuc" => Some(6),
            _ => None,
        };
        let mut initial_next_uid = self.modifier_engine.next_uid_snapshot();
        let mut dispatched_cbs: Vec<(u64, usize)> = Vec::new();
        let max_passes = if propagate_newly_added { 5 } else { 1 };
        let need_raw_multi = self.oracle.v2_modifier_oracle_enabled;

        for pass in 0..max_passes {
            if pass > 0 {
                let cur_next_uid = self.modifier_engine.next_uid_snapshot();
                if cur_next_uid == initial_next_uid {
                    break;
                }
                initial_next_uid = cur_next_uid;
            }
            let cbs = self.modifier_engine.collect_event_callbacks_compact(
                &self.bundle,
                event_name,
                owner_id,
                None,
                ctx.param_entity_id.as_deref(),
                exclude_uid,
                None,
                entity_positions.as_ref(),
                Some(&self.entities),
                need_raw_multi,
            );
            if cbs.is_empty() {
                break;
            }
            let mut ran_any = false;
            for cb_ref in cbs {
                if pass > 0 && dispatched_cbs.contains(&(cb_ref.mod_uid, cb_ref.cb_idx)) {
                    continue;
                }
                ran_any = true;
                if propagate_newly_added {
                    dispatched_cbs.push((cb_ref.mod_uid, cb_ref.cb_idx));
                }
                let guard_key = if let Some(ev_tag) = mod_lifecycle_event_tag {
                    let gk = (cb_ref.mod_uid, ev_tag);
                    if self.active_listener_events.contains(&gk) {
                        continue;
                    }
                    Some(gk)
                } else {
                    None
                };
                // Re-check liveness before executing each callback (no redundant modifier def lookup!)
                let (m_caster, m_owner, m_ability) = {
                    let Some(m_inst) = self.modifier_engine.get_modifier(cb_ref.mod_uid) else {
                        continue;
                    };
                    (
                        m_inst.caster_id.clone(),
                        m_inst.owner_id.clone(),
                        m_inst.ability_name.clone(),
                    )
                };
                let saved_caster = std::mem::replace(&mut ctx.caster_id, m_caster);
                let saved_owner = std::mem::replace(&mut ctx.modifier_owner_id, Some(m_owner));
                let saved_muid = std::mem::replace(&mut ctx.modifier_uid, Some(cb_ref.mod_uid));
                let saved_ability = std::mem::replace(&mut ctx.ability_name, m_ability);
                let saved_local_dyn = if ctx.local_dynamics.is_empty() {
                    None
                } else {
                    Some(ctx.local_dynamics.clone())
                };
                let saved_tpl_dyn = ctx.template_dynamics.clone();
                let saved_custom_str = if ctx.custom_strings.is_empty() {
                    None
                } else {
                    Some(ctx.custom_strings.clone())
                };
                let saved_delay_batch = if ctx.set_delay_zero_batch.is_empty() {
                    None
                } else {
                    Some(ctx.set_delay_zero_batch.clone())
                };
                let saved_delay_prev_av = if ctx.set_delay_zero_prev_av.is_empty() {
                    None
                } else {
                    Some(ctx.set_delay_zero_prev_av.clone())
                };
                if let Some(gk) = guard_key {
                    self.active_listener_events.insert(gk);
                }
                let is_on_phase1 = event_name == "OnPhase1";
                let phase1_top_level = is_on_phase1 && self.attack_scope_depth == 0;
                if is_on_phase1 {
                    self.in_modifier_phase1_depth += 1;
                    self.attack_scope_depth += 1;
                }
                // Note: damage_data & heal_data mutations intentionally stay on `ctx`.
                let mut exec_res = if let Some(raw_tasks) = cb_ref.raw_tasks.as_deref() {
                    self.execute_tasks(raw_tasks, ctx)
                } else {
                    self.execute_compiled_tasks(&cb_ref.compiled_tasks, ctx)
                };
                if is_on_phase1 {
                    self.attack_scope_depth = self.attack_scope_depth.saturating_sub(1);
                    if phase1_top_level && exec_res.is_ok() && !self.merged_attack_scope_active {
                        exec_res = self.settle_attack_boundary();
                    }
                    self.in_modifier_phase1_depth = self.in_modifier_phase1_depth.saturating_sub(1);
                }
                if let Some(gk) = guard_key {
                    self.active_listener_events.remove(&gk);
                }
                ctx.caster_id = saved_caster;
                ctx.modifier_owner_id = saved_owner;
                ctx.modifier_uid = saved_muid;
                ctx.ability_name = saved_ability;
                if let Some(prev) = saved_local_dyn {
                    ctx.local_dynamics = prev;
                } else if !ctx.local_dynamics.is_empty() {
                    ctx.local_dynamics.clear();
                }
                ctx.template_dynamics = saved_tpl_dyn;
                if let Some(prev) = saved_custom_str {
                    ctx.custom_strings = prev;
                } else if !ctx.custom_strings.is_empty() {
                    ctx.custom_strings.clear();
                }
                if let Some(prev) = saved_delay_batch {
                    ctx.set_delay_zero_batch = prev;
                } else if !ctx.set_delay_zero_batch.is_empty() {
                    ctx.set_delay_zero_batch.clear();
                }
                if let Some(prev) = saved_delay_prev_av {
                    ctx.set_delay_zero_prev_av = prev;
                } else if !ctx.set_delay_zero_prev_av.is_empty() {
                    ctx.set_delay_zero_prev_av.clear();
                }
                exec_res?;
            }
            if !ran_any {
                break;
            }
        }
        if event_name == "OnEndBreak" {
            if let Some(oid) = owner_id {
                if let Some(eb_ent) = self.get_entity_mut(oid) {
                    if !eb_ent.is_broken {
                        eb_ent.red_stance_active = false;
                        eb_ent.current_red_stance = 0.0;
                        eb_ent.red_stance_count = if eb_ent.max_red_stance > 0.0 {
                            eb_ent.base_red_stance_count.max(0)
                        } else {
                            0
                        };
                    }
                }
            }
        }
        Ok(())
    }

    pub fn execute_compiled_tasks(
        &mut self,
        tasks: &[crate::vm::ir::CompiledTask],
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        if self.task_depth >= 120 {
            let trace = self.task_trace.join(" -> ");
            return Err(format!(
                "max task_depth exceeded (ab={}, muid={:?}): {}",
                ctx.ability_name, ctx.modifier_uid, trace
            ));
        }
        self.task_depth += 1;
        if self.task_depth >= 100 {
            let mname = ctx
                .modifier_uid
                .and_then(|u| self.modifier_engine.get_modifier(u))
                .map(|m| m.name.as_str())
                .unwrap_or("");
            self.task_trace
                .push(format!("compiled[{}|{}]", ctx.ability_name, mname));
        }
        let mut res = Ok(());
        for task in tasks {
            if let Err(e) = self.execute_compiled_task(task, ctx) {
                res = Err(e);
                break;
            }
        }
        if self.task_depth >= 100 {
            self.task_trace.pop();
        }
        self.task_depth = self.task_depth.saturating_sub(1);
        res
    }

    #[inline]
    fn execute_compiled_task(
        &mut self,
        task: &crate::vm::ir::CompiledTask,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        use crate::vm::ir::CompiledTask as CT;
        match task {
            CT::Sequence(list) => {
                self.task_count += 1;
                self.execute_compiled_tasks(list, ctx)
            }
            CT::PredicateTaskList {
                pred,
                success,
                failed,
            } => {
                self.task_count += 1;
                self.sync_views_fast();
                let passed = crate::vm::predicates::eval_compiled_pred_node(self, pred, ctx)?;
                let branch = if passed { success } else { failed };
                if !branch.is_empty() {
                    self.execute_compiled_tasks(branch, ctx)?;
                }
                Ok(())
            }
            CT::DamageByAttackProperty(v) => {
                self.task_count += 1;
                if let Some(m) = v.as_object() {
                    self.exec_damage_by_attack_property(m, ctx)?;
                }
                Ok(())
            }
            CT::IncludeTemplate(tpl) => {
                self.task_count += 1;
                self.exec_compiled_include_template(tpl, ctx)
            }
            CT::SetDynamicValue(sdv) => {
                self.task_count += 1;
                self.sync_views_fast();
                let mut val = sdv.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                if let Some(map) = sdv.raw.as_object() {
                    if val < 0.0 && !self.non_negative_dynamics.is_empty() {
                        if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                            if self.non_negative_dynamics.contains(&(tid, sdv.key_hash)) {
                                val = 0.0;
                            }
                        }
                    }
                    self.write_dynamic_scoped(map, ctx, sdv.key_hash, val)?;
                }
                Ok(())
            }
            CT::SetDynamicValueByAddValue(sdv) => {
                self.task_count += 1;
                self.sync_views_fast();
                let Some(map) = sdv.raw.as_object() else {
                    return Ok(());
                };
                let kh = sdv.key_hash;
                let scope = sdv.scope.as_ref();
                let delta = sdv.delta.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                let lo = sdv
                    .min
                    .as_ref()
                    .map(|s| s.eval(|h| self.resolve_hash_value(h, ctx), -1e18));
                let hi = sdv
                    .max
                    .as_ref()
                    .map(|s| s.eval(|h| self.resolve_hash_value(h, ctx), 1e18));
                if scope == "ContextTaskTemplate"
                    || (scope.is_empty()
                        && ctx
                            .template_dynamics
                            .as_ref()
                            .is_some_and(|td| td.contains_key(&kh)))
                {
                    let cur = self.resolve_hash_value(kh, ctx);
                    let mut nxt = cur + delta;
                    if let Some(mv) = lo {
                        nxt = nxt.max(mv);
                    }
                    if let Some(mv) = hi {
                        nxt = nxt.min(mv);
                    }
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, nxt);
                    } else {
                        ctx.local_dynamics.insert(kh, nxt);
                    }
                } else {
                    let targets = self.dyn_scope_entities(map, ctx);
                    for tid in targets {
                        let mod_cur = if let Some(uid) = ctx.modifier_uid {
                            if scope == "Modifier" || scope == "ContextModifier" {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.dynamic_values.get(&kh).copied())
                            } else if !matches!(
                                scope,
                                "ContextCaster" | "SummonerEntity" | "TargetEntity"
                            ) {
                                self.modifier_engine.get_modifier(uid).and_then(|m| {
                                    let owner_ok =
                                        !map.contains_key("TargetType") || tid == m.owner_id;
                                    let belongs = owner_ok
                                        && (m.dynamic_values.contains_key(&kh)
                                            || self
                                                .bundle
                                                .lookup_modifier(&m.name, &m.ability_name)
                                                .is_some_and(|def| {
                                                    def.dynamic_float_keys.contains(&kh)
                                                }));
                                    if belongs {
                                        m.dynamic_values.get(&kh).copied()
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let cur = mod_cur
                            .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                            .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                        let mut nxt = cur + delta;
                        if let Some(mv) = lo {
                            nxt = nxt.max(mv);
                        }
                        if let Some(mv) = hi {
                            nxt = nxt.min(mv);
                        }
                        self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
                    }
                }
                Ok(())
            }
            CT::ModifyDamageData(entries) => {
                self.task_count += 1;
                if ctx.damage_data.is_none() || entries.is_empty() {
                    return Ok(());
                }
                let n = entries.len();
                if n <= 8 {
                    let mut vals = [0.0f64; 8];
                    for (i, entry) in entries.iter().enumerate() {
                        vals[i] = entry.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                    }
                    if let Some(dd) = ctx.damage_data.as_mut() {
                        for (entry, &val) in entries.iter().zip(&vals[..n]) {
                            if let Some(slot) = dd.get_mut(entry.key.as_ref()) {
                                *slot = if entry.is_set { val } else { *slot + val };
                            } else {
                                dd.insert(entry.key.to_string(), val);
                            }
                        }
                    }
                } else {
                    let vals: Vec<f64> = entries
                        .iter()
                        .map(|entry| entry.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0))
                        .collect();
                    if let Some(dd) = ctx.damage_data.as_mut() {
                        for (entry, val) in entries.iter().zip(vals) {
                            if let Some(slot) = dd.get_mut(entry.key.as_ref()) {
                                *slot = if entry.is_set { val } else { *slot + val };
                            } else {
                                dd.insert(entry.key.to_string(), val);
                            }
                        }
                    }
                }
                Ok(())
            }
            CT::StackProperty(sp) => {
                self.task_count += 1;
                let val = sp.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                if let Some(uid) = ctx.modifier_uid {
                    let is_deferred = self.deferred_hp_sync_uids.contains(&uid);
                    let owner_opt = self
                        .modifier_engine
                        .get_modifier(uid)
                        .map(|m| m.owner_id.clone());
                    if sp.alive_only_check {
                        if let Some(oid) = owner_opt.as_deref() {
                            if oid != "__LEVEL__"
                                && oid != "__LIGHT_TEAM__"
                                && self.get_entity(oid).is_some_and(|e| e.vm_limbo_pending)
                            {
                                return Ok(());
                            }
                        }
                    }
                    let old_max = if !is_deferred && sp.is_max_hp_prop {
                        owner_opt.as_deref().map(|oid| {
                            self.calculate_entity_stat(oid, StatType::MaxHpPercent, false, None)
                        })
                    } else {
                        None
                    };
                    self.modifier_engine.stack_property(
                        uid,
                        sp.prop_name.as_ref(),
                        val,
                        sp.is_convert,
                        sp.is_refresh,
                    );
                    if !is_deferred {
                        if let Some(oid) = owner_opt {
                            if sp.is_dirty_hp_ratio {
                                self.recompute_dirty_hp_ratio(&oid)?;
                            } else if sp.is_speed_override {
                                let cur_val = self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.properties.get("SpeedOverride").copied())
                                    .unwrap_or(val);
                                self.apply_speed_override_side_effect(&oid, cur_val);
                            } else if sp.is_base_speed {
                                self.recompute_countdown_base_speed(&oid);
                            }
                            if let Some(om) = old_max {
                                self.sync_entity_hp_after_max_hp_change(&oid, om, false);
                            }
                            self.check_property_changes(Some(&oid))?;
                        }
                    }
                }
                Ok(())
            }
            CT::SetModifierDynamicValue(smdv) => {
                self.task_count += 1;
                if let Some(uid) = ctx.modifier_uid {
                    let val = smdv.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                    let old_val = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.dynamic_values.get(&smdv.key_hash).copied())
                        .unwrap_or(0.0);
                    let new_val = match smdv.func {
                        crate::vm::ir::ModDynFunc::Add => old_val + val,
                        crate::vm::ir::ModDynFunc::Sub => old_val - val,
                        crate::vm::ir::ModDynFunc::Mul => old_val * val,
                        crate::vm::ir::ModDynFunc::MaxSet => old_val.max(val),
                        crate::vm::ir::ModDynFunc::MinSet => old_val.min(val),
                        crate::vm::ir::ModDynFunc::Set => val,
                    };
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.dynamic_values.insert(smdv.key_hash, new_val);
                    }
                    if (new_val - old_val).abs() > 1e-12 {
                        self.check_dynamic_value_changes(
                            None,
                            Some(uid),
                            smdv.key_hash,
                            old_val,
                            new_val,
                        )?;
                    }
                }
                Ok(())
            }
            CT::Raw(v) => self.execute_task(v, ctx),
        }
    }

    pub fn execute_tasks(&mut self, tasks: &[Value], ctx: &mut ExecutionContext) -> Result<(), String> {
        if self.task_depth >= 120 {
            let trace = self.task_trace.join(" -> ");
            return Err(format!("max task_depth exceeded (ab={}, muid={:?}): {}", ctx.ability_name, ctx.modifier_uid, trace));
        }
        self.task_depth += 1;
        if self.task_depth >= 100 {
            let first_t = tasks
                .first()
                .and_then(Value::as_object)
                .and_then(|m| m.get("$type"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let mname = ctx
                .modifier_uid
                .and_then(|u| self.modifier_engine.get_modifier(u))
                .map(|m| m.name.as_str())
                .unwrap_or("");
            self.task_trace.push(format!("{}[{}|{}]", first_t, ctx.ability_name, mname));
        }
        let mut res = Ok(());
        let check_layer_hint = self.oracle.v2_modifier_oracle_enabled && tasks.len() >= 2;
        for (idx, task) in tasks.iter().enumerate() {
            if check_layer_hint && idx + 1 < tasks.len() {
                let tt = task.get("$type").and_then(Value::as_str).unwrap_or("");
                if tt == "RPG.GameCore.LoopExecuteTaskList" || tt == "RPG.GameCore.PredicateTaskList" {
                    let mut hashes = Vec::new();
                    Self::find_random_chance_written_dyn_hashes(task, &mut hashes);
                    let mut matched_hint: Option<(Vec<String>, i32)> = None;
                    for kh in hashes {
                        let mut mods = Vec::new();
                        Self::find_layer_add_mods_for_hash(&tasks[idx + 1..], kh, &mut mods);
                        if !mods.is_empty() {
                            matched_hint = Some((mods, kh));
                            break;
                        }
                    }
                    if let Some(hint) = matched_hint {
                        let prev_hint = std::mem::replace(&mut self.pending_layer_bonus_hint, Some(hint));
                        let r = self.execute_task(task, ctx);
                        self.pending_layer_bonus_hint = prev_hint;
                        if let Err(e) = r {
                            res = Err(e);
                            break;
                        }
                        continue;
                    }
                }
            }
            if let Err(e) = self.execute_task(task, ctx) {
                res = Err(e);
                break;
            }
        }
        if self.task_depth >= 100 {
            self.task_trace.pop();
        }
        self.task_depth = self.task_depth.saturating_sub(1);
        res
    }

    fn eval_predicate_task_list_chance(
        &mut self,
        pred_val: Option<&Value>,
        succ_val: Option<&Value>,
        fail_val: Option<&Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<bool, String> {
        let mut action_delay_override: Option<bool> = None;
        if !self.oracle.enemy_action_delay_deltas.is_empty() {
            if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) = (succ_val, fail_val) {
                if succ_l.len() == 1 && fail_l.len() == 1 {
                    if let (Some(s0), Some(f0)) = (succ_l[0].as_object(), fail_l[0].as_object()) {
                        if s0.get("$type").and_then(Value::as_str)
                            == Some("RPG.GameCore.ModifyActionDelay")
                            && f0.get("$type").and_then(Value::as_str)
                                == Some("RPG.GameCore.ModifyActionDelay")
                            && s0.get("AddNormalizedValue").is_some()
                            && f0.get("AddNormalizedValue").is_some()
                        {
                            let v_s =
                                self.eval_dynamic_value(s0.get("AddNormalizedValue"), ctx, 0.0);
                            let v_f =
                                self.eval_dynamic_value(f0.get("AddNormalizedValue"), ctx, 0.0);
                            if (v_s - v_f).abs() > 1e-6 {
                                let resolved = s0
                                    .get("TargetType")
                                    .map(|ts| resolve_target_type(self, Some(ts), ctx))
                                    .unwrap_or_default();
                                let tgt_id = resolved
                                    .into_iter()
                                    .next()
                                    .or_else(|| ctx.param_entity_id.clone())
                                    .or_else(|| ctx.modifier_owner_id.clone())
                                    .unwrap_or_default();
                                let t_uid = self
                                    .get_entity(&tgt_id)
                                    .map(|e| e.avatar_id as i32)
                                    .unwrap_or(0);
                                let spd = if t_uid != 0 {
                                    self.calculate_entity_stat(
                                        &tgt_id,
                                        StatType::Speed,
                                        false,
                                        None,
                                    )
                                } else {
                                    0.0
                                };
                                if t_uid != 0 && spd > 0.0 {
                                    let cur_av = self.current_av;
                                    for (d_av, d_uid, d_val, used) in
                                        self.oracle.enemy_action_delay_deltas.iter_mut()
                                    {
                                        if *used || *d_uid != t_uid || (cur_av - *d_av).abs() > 0.30
                                        {
                                            continue;
                                        }
                                        let obs_norm = *d_val * spd / 10000.0;
                                        let err_s = (obs_norm - v_s).abs();
                                        let err_f = (obs_norm - v_f).abs();
                                        if err_s.min(err_f) <= 2e-3 {
                                            *used = true;
                                            action_delay_override = Some(err_s <= err_f);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(ov) = action_delay_override {
            return Ok(ov);
        }
        if self.oracle.v2_modifier_oracle_enabled {
            let mut hint_mods = Vec::new();
            if let Some(sl) = succ_val {
                Self::collect_task_modifier_names(sl, &mut hint_mods);
            }
            let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
            let r = eval_predicate(self, pred_val, ctx);
            self.pending_chance_hint_mods = prev;
            return r;
        }
        eval_predicate(self, pred_val, ctx)
    }

    fn check_skipped_random_config_oracle(
        &mut self,
        taken: &[Value],
        skipped: &[Value],
        caster_id: &str,
    ) {
        for sk in skipped {
            let Some(sk_obj) = sk.as_object() else {
                continue;
            };
            if sk_obj.get("$type").and_then(Value::as_str) != Some("RPG.GameCore.RandomConfig") {
                continue;
            }
            let Some(Value::Array(rc_tlist)) = sk_obj.get("TaskList") else {
                continue;
            };
            let mut matched_idx: Option<usize> = None;
            for (idx, rc_item) in rc_tlist.iter().enumerate() {
                let matches = (taken.len() == 1 && rc_item == &taken[0])
                    || rc_item
                        .as_array()
                        .is_some_and(|arr| arr.as_slice() == taken);
                if matches {
                    matched_idx = Some(idx);
                    break;
                }
            }
            if let Some(midx) = matched_idx {
                self.skip_random_config_oracle(caster_id, midx);
                break;
            }
        }
    }

    fn exec_set_dynamic_value_by_add_value(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let mut dk_val: Option<&Value> = None;
        let mut k_val: Option<&Value> = None;
        let mut add_val: Option<&Value> = None;
        let mut val_v: Option<&Value> = None;
        let mut min_v: Option<&Value> = None;
        let mut max_v: Option<&Value> = None;
        let mut scope = "";
        for (k, v) in map {
            let kb = k.as_bytes();
            match (kb.len(), kb.first().copied()) {
                (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                (8, Some(b'A')) if kb == b"AddValue" => add_val = Some(v),
                (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                (3, Some(b'M')) if kb == b"Min" => min_v = Some(v),
                (3, Some(b'M')) if kb == b"Max" => max_v = Some(v),
                (12, Some(b'C')) if kb == b"ContextScope" => scope = v.as_str().unwrap_or(""),
                _ => {}
            }
        }
        let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
        let delta = self.eval_dynamic_value(add_val.or(val_v), ctx, 0.0);
        let lo = min_v.map(|v| self.eval_dynamic_value(Some(v), ctx, -1e18));
        let hi = max_v.map(|v| self.eval_dynamic_value(Some(v), ctx, 1e18));
        if scope == "ContextTaskTemplate"
            || (scope.is_empty()
                && ctx
                    .template_dynamics
                    .as_ref()
                    .is_some_and(|td| td.contains_key(&kh)))
        {
            let cur = self.resolve_hash_value(kh, ctx);
            let mut nxt = cur + delta;
            if let Some(mv) = lo {
                nxt = nxt.max(mv);
            }
            if let Some(mv) = hi {
                nxt = nxt.min(mv);
            }
            if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                td.insert(kh, nxt);
            } else {
                ctx.local_dynamics.insert(kh, nxt);
            }
        } else {
            let targets = self.dyn_scope_entities(map, ctx);
            for tid in targets {
                let mod_cur = if let Some(uid) = ctx.modifier_uid {
                    if scope == "Modifier" || scope == "ContextModifier" {
                        self.modifier_engine
                            .get_modifier(uid)
                            .and_then(|m| m.dynamic_values.get(&kh).copied())
                    } else if !matches!(
                        scope,
                        "ContextCaster" | "SummonerEntity" | "TargetEntity"
                    ) {
                        self.modifier_engine.get_modifier(uid).and_then(|m| {
                            let owner_ok = !map.contains_key("TargetType") || tid == m.owner_id;
                            let belongs = owner_ok
                                && (m.dynamic_values.contains_key(&kh)
                                    || self
                                        .bundle
                                        .lookup_modifier(&m.name, &m.ability_name)
                                        .is_some_and(|def| def.dynamic_float_keys.contains(&kh)));
                            if belongs {
                                m.dynamic_values.get(&kh).copied()
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let cur = mod_cur
                    .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                    .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                let mut nxt = cur + delta;
                if let Some(mv) = lo {
                    nxt = nxt.max(mv);
                }
                if let Some(mv) = hi {
                    nxt = nxt.min(mv);
                }
                self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
            }
        }
        Ok(())
    }

    pub fn execute_task(&mut self, task: &Value, ctx: &mut ExecutionContext) -> Result<(), String> {
        let Some(map) = task.as_object() else {
            return Ok(());
        };
        let t = if let Some((k, v)) = map.iter().next() {
            let kb = k.as_bytes();
            if kb.len() == 5 && kb == b"$type" {
                v.as_str().unwrap_or("")
            } else {
                map.get("$type").and_then(Value::as_str).unwrap_or("")
            }
        } else {
            ""
        };
        if t.is_empty() {
            return Ok(());
        }
        self.task_count += 1;
        let short_t = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
        if let Some(tag) = crate::vm::ir::TaskOpTag::from_type_str(short_t) {
            use crate::vm::ir::TaskOpTag as T;
            match tag {
                T::SequenceConfig | T::ApplyOperation => {
                    if let Some(Value::Array(list)) = map.get("TaskList") {
                        self.execute_tasks(list, ctx)?;
                    }
                    return Ok(());
                }
                T::IncludeTaskListTemplate | T::IncludeGlobalTaskListTemplate => {
                    self.exec_include_template(map, ctx)?;
                    return Ok(());
                }
                T::DamageByAttackProperty => {
                    self.exec_damage_by_attack_property(map, ctx)?;
                    return Ok(());
                }
                T::PredicateTaskList => {
                    self.sync_views_fast();
                    let mut pred_val: Option<&Value> = None;
                    let mut succ_val: Option<&Value> = None;
                    let mut fail_val: Option<&Value> = None;
                    for (k, v) in map {
                        let kb = k.as_bytes();
                        match (kb.len(), kb.first().copied()) {
                            (9, Some(b'P')) if kb == b"Predicate" => pred_val = Some(v),
                            (15, Some(b'S')) if kb == b"SuccessTaskList" => succ_val = Some(v),
                            (14, Some(b'F')) if kb == b"FailedTaskList" => fail_val = Some(v),
                            _ => {}
                        }
                    }
                    let oracle_check_chance = !self.oracle.enemy_action_delay_deltas.is_empty()
                        || self.oracle.v2_modifier_oracle_enabled;
                    let is_random_chance = oracle_check_chance
                        && pred_val
                            .and_then(|p| p.get("$type"))
                            .and_then(Value::as_str)
                            == Some("RPG.GameCore.ByRandomChance");
                    let passed = if !oracle_check_chance {
                        eval_predicate(self, pred_val, ctx)?
                    } else if is_random_chance {
                        self.eval_predicate_task_list_chance(pred_val, succ_val, fail_val, ctx)?
                    } else {
                        eval_predicate(self, pred_val, ctx)?
                    };
                    let (taken_val, skipped_val) = if passed {
                        (succ_val, fail_val)
                    } else {
                        (fail_val, succ_val)
                    };
                    if !self.oracle.random_config_oracle.borrow().is_empty() {
                        if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                            (taken_val, skipped_val)
                        {
                            if !taken.is_empty() && !skipped.is_empty() {
                                self.check_skipped_random_config_oracle(taken, skipped, &ctx.caster_id);
                            }
                        }
                    }
                    if let Some(Value::Array(list)) = taken_val {
                        self.execute_tasks(list, ctx)?;
                    }
                    return Ok(());
                }
                T::SetDynamicValue => {
                    self.sync_views_fast();
                    let mut dk_val: Option<&Value> = None;
                    let mut k_val: Option<&Value> = None;
                    let mut val_v: Option<&Value> = None;
                    let mut rv_val: Option<&Value> = None;
                    for (k, v) in map {
                        let kb = k.as_bytes();
                        match (kb.len(), kb.first().copied()) {
                            (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                            (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                            (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                            (10, Some(b'R')) if kb == b"ResetValue" => rv_val = Some(v),
                            _ => {}
                        }
                    }
                    let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
                    let mut val = self.eval_dynamic_value(val_v.or(rv_val), ctx, 0.0);
                    if val < 0.0 && !self.non_negative_dynamics.is_empty() {
                        if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                            if self.non_negative_dynamics.contains(&(tid, kh)) {
                                val = 0.0;
                            }
                        }
                    }
                    self.write_dynamic_scoped(map, ctx, kh, val)?;
                    return Ok(());
                }
                T::SetDynamicValueByAddValue => {
                    self.sync_views_fast();
                    return self.exec_set_dynamic_value_by_add_value(map, ctx);
                }
            }
        }
        let stb = short_t.as_bytes();
        // Ultra-hot task fast-path dispatch via (len, first_byte) to avoid linear string compares.
        match (stb.len(), stb.first().copied()) {
            (17, Some(b'P')) if stb == b"PredicateTaskList" => {
                self.sync_views_fast();
                let mut pred_val: Option<&Value> = None;
                let mut succ_val: Option<&Value> = None;
                let mut fail_val: Option<&Value> = None;
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (9, Some(b'P')) if kb == b"Predicate" => pred_val = Some(v),
                        (15, Some(b'S')) if kb == b"SuccessTaskList" => succ_val = Some(v),
                        (14, Some(b'F')) if kb == b"FailedTaskList" => fail_val = Some(v),
                        _ => {}
                    }
                }
                let oracle_check_chance = !self.oracle.enemy_action_delay_deltas.is_empty()
                    || self.oracle.v2_modifier_oracle_enabled;
                let is_random_chance = oracle_check_chance
                    && pred_val
                        .and_then(|p| p.get("$type"))
                        .and_then(Value::as_str)
                        == Some("RPG.GameCore.ByRandomChance");
                let mut action_delay_override: Option<bool> = None;
                if is_random_chance && !self.oracle.enemy_action_delay_deltas.is_empty() {
                    if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) =
                        (succ_val, fail_val)
                    {
                        if succ_l.len() == 1 && fail_l.len() == 1 {
                            if let (Some(s0), Some(f0)) = (succ_l[0].as_object(), fail_l[0].as_object()) {
                                if s0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && f0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && s0.get("AddNormalizedValue").is_some()
                                    && f0.get("AddNormalizedValue").is_some()
                                {
                                    let v_s = self.eval_dynamic_value(s0.get("AddNormalizedValue"), ctx, 0.0);
                                    let v_f = self.eval_dynamic_value(f0.get("AddNormalizedValue"), ctx, 0.0);
                                    if (v_s - v_f).abs() > 1e-6 {
                                        let resolved = s0
                                            .get("TargetType")
                                            .map(|ts| resolve_target_type(self, Some(ts), ctx))
                                            .unwrap_or_default();
                                        let tgt_id = resolved
                                            .into_iter()
                                            .next()
                                            .or_else(|| ctx.param_entity_id.clone())
                                            .or_else(|| ctx.modifier_owner_id.clone())
                                            .unwrap_or_default();
                                        let t_uid = self
                                            .get_entity(&tgt_id)
                                            .map(|e| e.avatar_id as i32)
                                            .unwrap_or(0);
                                        let spd = if t_uid != 0 {
                                            self.calculate_entity_stat(&tgt_id, StatType::Speed, false, None)
                                        } else {
                                            0.0
                                        };
                                        if t_uid != 0 && spd > 0.0 {
                                            let cur_av = self.current_av;
                                            for (d_av, d_uid, d_val, used) in self.oracle.enemy_action_delay_deltas.iter_mut() {
                                                if *used || *d_uid != t_uid || (cur_av - *d_av).abs() > 0.30 {
                                                    continue;
                                                }
                                                let obs_norm = *d_val * spd / 10000.0;
                                                let err_s = (obs_norm - v_s).abs();
                                                let err_f = (obs_norm - v_f).abs();
                                                if err_s.min(err_f) <= 2e-3 {
                                                    *used = true;
                                                    action_delay_override = Some(err_s <= err_f);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let passed = if let Some(ov) = action_delay_override {
                    ov
                } else if self.oracle.v2_modifier_oracle_enabled && is_random_chance {
                    let mut hint_mods = Vec::new();
                    if let Some(sl) = succ_val {
                        Self::collect_task_modifier_names(sl, &mut hint_mods);
                    }
                    let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
                    let r = eval_predicate(self, pred_val, ctx);
                    self.pending_chance_hint_mods = prev;
                    r?
                } else {
                    eval_predicate(self, pred_val, ctx)?
                };
                let (taken_val, skipped_val) = if passed {
                    (succ_val, fail_val)
                } else {
                    (fail_val, succ_val)
                };
                if !self.oracle.random_config_oracle.borrow().is_empty() {
                    if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                        (taken_val, skipped_val)
                    {
                        if !taken.is_empty() && !skipped.is_empty() {
                            for sk in skipped {
                                let Some(sk_obj) = sk.as_object() else {
                                    continue;
                                };
                                if sk_obj.get("$type").and_then(Value::as_str)
                                    != Some("RPG.GameCore.RandomConfig")
                                {
                                    continue;
                                };
                                let Some(Value::Array(rc_tlist)) = sk_obj.get("TaskList") else {
                                    continue;
                                };
                                let mut matched_idx: Option<usize> = None;
                                for (idx, rc_item) in rc_tlist.iter().enumerate() {
                                    let matches = (taken.len() == 1 && rc_item == &taken[0])
                                        || rc_item
                                            .as_array()
                                            .is_some_and(|arr| arr.as_slice() == taken.as_slice());
                                    if matches {
                                        matched_idx = Some(idx);
                                        break;
                                    }
                                }
                                if let Some(midx) = matched_idx {
                                    self.skip_random_config_oracle(&ctx.caster_id, midx);
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(Value::Array(list)) = taken_val {
                    self.execute_tasks(list, ctx)?;
                }
                return Ok(());
            }
            (15, Some(b'S')) if stb == b"SetDynamicValue" => {
                self.sync_views_fast();
                let mut dk_val: Option<&Value> = None;
                let mut k_val: Option<&Value> = None;
                let mut val_v: Option<&Value> = None;
                let mut rv_val: Option<&Value> = None;
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                        (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                        (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                        (10, Some(b'R')) if kb == b"ResetValue" => rv_val = Some(v),
                        _ => {}
                    }
                }
                let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
                let mut val = self.eval_dynamic_value(val_v.or(rv_val), ctx, 0.0);
                if val < 0.0 && !self.non_negative_dynamics.is_empty() {
                    if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                        if self.non_negative_dynamics.contains(&(tid, kh)) {
                            val = 0.0;
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, val)?;
                return Ok(());
            }
            (25, Some(b'S')) if stb == b"SetDynamicValueByAddValue" => {
                self.sync_views_fast();
                let mut dk_val: Option<&Value> = None;
                let mut k_val: Option<&Value> = None;
                let mut add_val: Option<&Value> = None;
                let mut val_v: Option<&Value> = None;
                let mut min_v: Option<&Value> = None;
                let mut max_v: Option<&Value> = None;
                let mut scope = "";
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                        (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                        (8, Some(b'A')) if kb == b"AddValue" => add_val = Some(v),
                        (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                        (3, Some(b'M')) if kb == b"Min" => min_v = Some(v),
                        (3, Some(b'M')) if kb == b"Max" => max_v = Some(v),
                        (12, Some(b'C')) if kb == b"ContextScope" => {
                            scope = v.as_str().unwrap_or("")
                        }
                        _ => {}
                    }
                }
                let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
                let delta = self.eval_dynamic_value(add_val.or(val_v), ctx, 0.0);
                let lo = min_v.map(|v| self.eval_dynamic_value(Some(v), ctx, -1e18));
                let hi = max_v.map(|v| self.eval_dynamic_value(Some(v), ctx, 1e18));
                if scope == "ContextTaskTemplate"
                    || (scope.is_empty()
                        && ctx
                            .template_dynamics
                            .as_ref()
                            .is_some_and(|td| td.contains_key(&kh)))
                {
                    let cur = self.resolve_hash_value(kh, ctx);
                    let mut nxt = cur + delta;
                    if let Some(mv) = lo {
                        nxt = nxt.max(mv);
                    }
                    if let Some(mv) = hi {
                        nxt = nxt.min(mv);
                    }
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, nxt);
                    } else {
                        ctx.local_dynamics.insert(kh, nxt);
                    }
                } else {
                    let targets = self.dyn_scope_entities(map, ctx);
                    for tid in targets {
                        let mod_cur = if let Some(uid) = ctx.modifier_uid {
                            if scope == "Modifier" || scope == "ContextModifier" {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.dynamic_values.get(&kh).copied())
                            } else if !matches!(
                                scope,
                                "ContextCaster" | "SummonerEntity" | "TargetEntity"
                            ) {
                                self.modifier_engine.get_modifier(uid).and_then(|m| {
                                    let owner_ok =
                                        !map.contains_key("TargetType") || tid == m.owner_id;
                                    let belongs = owner_ok
                                        && (m.dynamic_values.contains_key(&kh)
                                            || self
                                                .bundle
                                                .lookup_modifier(&m.name, &m.ability_name)
                                                .is_some_and(|def| {
                                                    def.dynamic_float_keys.contains(&kh)
                                                }));
                                    if belongs {
                                        m.dynamic_values.get(&kh).copied()
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let cur = mod_cur
                            .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                            .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                        let mut nxt = cur + delta;
                        if let Some(mv) = lo {
                            nxt = nxt.max(mv);
                        }
                        if let Some(mv) = hi {
                            nxt = nxt.min(mv);
                        }
                        self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
                    }
                }
                return Ok(());
            }
            (14, Some(b'S')) if stb == b"SequenceConfig" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
                return Ok(());
            }
            (14, Some(b'A')) if stb == b"ApplyOperation" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
                return Ok(());
            }
            (23, Some(b'I')) if stb == b"IncludeTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
                return Ok(());
            }
            (29, Some(b'I')) if stb == b"IncludeGlobalTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
                return Ok(());
            }
            (22, Some(b'D')) if stb == b"DamageByAttackProperty" => {
                self.exec_damage_by_attack_property(map, ctx)?;
                return Ok(());
            }
            _ => {}
        }

        match short_t {
            // ==================== Control Flow ====================
            "SequenceConfig" | "ApplyOperation" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
            }
            "PerformDelayExecute" => {
                let tlist = map
                    .get("PerformTaskList")
                    .or_else(|| map.get("TaskList"))
                    .and_then(Value::as_array)
                    .cloned();
                if let Some(list) = tlist {
                    if let Some(tt_spec) = map.get("TargetType") {
                        self.sync_views_fast();
                        let targets = resolve_target_type(self, Some(tt_spec), ctx);
                        for tid in targets {
                            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                            ctx.param_entity_stack.push(prev_p1.clone());
                            let prev_at = std::mem::replace(&mut ctx.ability_target_ids, vec![tid]);
                            let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                            let saved_td = ctx.template_dynamics.clone();
                            let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                            let r = self.execute_tasks(&list, ctx);
                            ctx.param_entity_stack.pop();
                            ctx.param_entity_id = prev_p1;
                            ctx.ability_target_ids = prev_at;
                            if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                            ctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                            r?;
                        }
                    } else {
                        self.execute_tasks(&list, ctx)?;
                    }
                }
            }
            "RandomConfig" => {
                if let Some(Value::Array(tlist)) = map.get("TaskList") {
                    if !tlist.is_empty() {
                        let mut best_idx = 0usize;
                        let mut picked_branch: Option<usize> = None;
                        if self.oracle.aha_active
                            && ctx.caster_id == self.oracle.aha_be_name
                            && ctx.ability_name.starts_with("BattleEventAbility_Elation_00_Skill41")
                            && self.oracle.aha_bounce_cursor < self.oracle.aha_bounces.len()
                        {
                            let item = self.oracle.aha_bounces[self.oracle.aha_bounce_cursor].clone();
                            let br = if item.0 == "light" { 0usize } else { 1usize };
                            if br < tlist.len() {
                                self.oracle.aha_bounce_cursor += 1;
                                *self.oracle.aha_current_bounce.borrow_mut() = Some(item);
                                picked_branch = Some(br);
                            }
                        }
                        if picked_branch.is_none() {
                            picked_branch = self.pick_random_config_oracle(&ctx.caster_id, tlist.len());
                        }
                        if picked_branch.is_none() {
                            picked_branch = self.pick_v2_random_config_branch(ctx, tlist);
                        }
                        if let Some(oracle_idx) = picked_branch {
                            best_idx = oracle_idx;
                        } else if let Some(Value::Array(odds)) = map.get("OddsList") {
                            let n = odds.len().min(tlist.len());
                            if self.free_run_rng_seed.is_some() {
                                let mut weights: Vec<f64> = Vec::with_capacity(n);
                                let mut sum_w = 0.0_f64;
                                for i in 0..n {
                                    let w = self.eval_dynamic_value(Some(&odds[i]), ctx, 0.0).max(0.0);
                                    weights.push(w);
                                    sum_w += w;
                                }
                                if sum_w > 0.0 {
                                    let mut r = self.next_rng_f64() * sum_w;
                                    let mut picked = n.saturating_sub(1);
                                    for (i, w) in weights.iter().enumerate() {
                                        if *w <= 0.0 {
                                            continue;
                                        }
                                        if r < *w {
                                            picked = i;
                                            break;
                                        }
                                        r -= *w;
                                    }
                                    best_idx = picked;
                                }
                            } else {
                                let mut best_w = 0.0_f64;
                                let mut any_pos = false;
                                for i in 0..n {
                                    let w = self.eval_dynamic_value(Some(&odds[i]), ctx, 0.0);
                                    if w > 0.0 && (!any_pos || w > best_w) {
                                        any_pos = true;
                                        best_w = w;
                                        best_idx = i;
                                    }
                                }
                            }
                        }
                        match &tlist[best_idx] {
                            Value::Object(_) => self.execute_task(&tlist[best_idx], ctx)?,
                            Value::Array(arr) => self.execute_tasks(arr, ctx)?,
                            _ => {}
                        }
                    }
                }
            }
            "PredicateTaskList" => {
                self.sync_views_fast();
                let pred_val = map.get("Predicate");
                let succ_val = map.get("SuccessTaskList");
                let fail_val = map.get("FailedTaskList");
                let is_random_chance = pred_val
                    .and_then(|p| p.get("$type"))
                    .and_then(Value::as_str)
                    == Some("RPG.GameCore.ByRandomChance");
                let mut action_delay_override: Option<bool> = None;
                if is_random_chance && !self.oracle.enemy_action_delay_deltas.is_empty() {
                    if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) =
                        (succ_val, fail_val)
                    {
                        if succ_l.len() == 1 && fail_l.len() == 1 {
                            if let (Some(s0), Some(f0)) = (succ_l[0].as_object(), fail_l[0].as_object()) {
                                if s0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && f0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && s0.get("AddNormalizedValue").is_some()
                                    && f0.get("AddNormalizedValue").is_some()
                                {
                                    let v_s = self.eval_dynamic_value(s0.get("AddNormalizedValue"), ctx, 0.0);
                                    let v_f = self.eval_dynamic_value(f0.get("AddNormalizedValue"), ctx, 0.0);
                                    if (v_s - v_f).abs() > 1e-6 {
                                        let resolved = s0
                                            .get("TargetType")
                                            .map(|ts| resolve_target_type(self, Some(ts), ctx))
                                            .unwrap_or_default();
                                        let tgt_id = resolved
                                            .into_iter()
                                            .next()
                                            .or_else(|| ctx.param_entity_id.clone())
                                            .or_else(|| ctx.modifier_owner_id.clone())
                                            .unwrap_or_default();
                                        let t_uid = self
                                            .get_entity(&tgt_id)
                                            .map(|e| e.avatar_id as i32)
                                            .unwrap_or(0);
                                        let spd = if t_uid != 0 {
                                            self.calculate_entity_stat(&tgt_id, StatType::Speed, false, None)
                                        } else {
                                            0.0
                                        };
                                        if t_uid != 0 && spd > 0.0 {
                                            let cur_av = self.current_av;
                                            for (d_av, d_uid, d_val, used) in self.oracle.enemy_action_delay_deltas.iter_mut() {
                                                if *used || *d_uid != t_uid || (cur_av - *d_av).abs() > 0.30 {
                                                    continue;
                                                }
                                                let obs_norm = *d_val * spd / 10000.0;
                                                let err_s = (obs_norm - v_s).abs();
                                                let err_f = (obs_norm - v_f).abs();
                                                if err_s.min(err_f) <= 2e-3 {
                                                    *used = true;
                                                    action_delay_override = Some(err_s <= err_f);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let passed = if let Some(ov) = action_delay_override {
                    ov
                } else if self.oracle.v2_modifier_oracle_enabled && is_random_chance {
                    let mut hint_mods = Vec::new();
                    if let Some(sl) = succ_val {
                        Self::collect_task_modifier_names(sl, &mut hint_mods);
                    }
                    let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
                    let r = eval_predicate(self, pred_val, ctx);
                    self.pending_chance_hint_mods = prev;
                    r?
                } else {
                    eval_predicate(self, pred_val, ctx)?
                };
                let (taken_val, skipped_val) = if passed {
                    (succ_val, fail_val)
                } else {
                    (fail_val, succ_val)
                };
                if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                    (taken_val, skipped_val)
                {
                    if !taken.is_empty() && !skipped.is_empty() {
                        for sk in skipped {
                            let Some(sk_obj) = sk.as_object() else {
                                continue;
                            };
                            if sk_obj.get("$type").and_then(Value::as_str)
                                != Some("RPG.GameCore.RandomConfig")
                            {
                                continue;
                            }
                            let Some(Value::Array(rc_tlist)) = sk_obj.get("TaskList") else {
                                continue;
                            };
                            let mut matched_idx: Option<usize> = None;
                            for (idx, rc_item) in rc_tlist.iter().enumerate() {
                                let matches = (taken.len() == 1 && rc_item == &taken[0])
                                    || rc_item
                                        .as_array()
                                        .is_some_and(|arr| arr.as_slice() == taken.as_slice());
                                if matches {
                                    matched_idx = Some(idx);
                                    break;
                                }
                            }
                            if let Some(midx) = matched_idx {
                                self.skip_random_config_oracle(&ctx.caster_id, midx);
                                break;
                            }
                        }
                    }
                }
                if let Some(Value::Array(list)) = taken_val {
                    self.execute_tasks(list, ctx)?;
                }
            }
            "SwitchCase" => {
                self.sync_views_fast();
                if let Some(Value::Array(cases)) = map.get("TaskList") {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            if eval_predicate(self, cm.get("Predicate"), ctx)? {
                                if let Some(Value::Array(tl)) = cm.get("SuccessTaskList").or_else(|| cm.get("TaskList")) {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                break;
                            }
                        }
                    }
                }
            }
            "SwitchCaseByDynamicValue" => {
                let val = if let Some(sw) = map.get("Switch").or_else(|| map.get("DynamicValue")) {
                    self.eval_dynamic_value(Some(sw), ctx, 0.0)
                } else if let Some(dk) = map.get("DynamicKey").and_then(parse_hash_from_value) {
                    self.resolve_hash_value(dk, ctx)
                } else {
                    0.0
                };
                let cmp_type = map
                    .get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal");
                let mut matched = false;
                let cases = map
                    .get("CaseTaskList")
                    .or_else(|| map.get("CaseList"))
                    .or_else(|| map.get("Cases"));
                if let Some(Value::Array(cases)) = cases {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            let cv = self.eval_dynamic_value(
                                cm.get("Case").or_else(|| cm.get("Value")),
                                ctx,
                                f64::NAN,
                            );
                            let case_cmp = cm
                                .get("CompareType")
                                .and_then(Value::as_str)
                                .unwrap_or(cmp_type);
                            if !cv.is_nan() && compare_values(val, cv, case_cmp)? {
                                if let Some(Value::Array(tl)) = cm.get("TaskList") {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched {
                    if let Some(Value::Array(def_tl)) = map.get("DefaultTaskList") {
                        self.execute_tasks(def_tl, ctx)?;
                    }
                }
            }
            "SwitchCaseByTeammateCount" => {
                self.sync_views_fast();
                let caster_is_enemy = self
                    .get_entity(&ctx.caster_id)
                    .is_some_and(|e| e.is_enemy);
                let count = self
                    .entities
                    .iter()
                    .filter(|e| {
                        e.is_enemy == caster_is_enemy
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                            && !e.is_stage_controller
                            && !e.is_battle_event
                            && !e.is_countdown
                    })
                    .count() as f64;
                let cmp_type = map
                    .get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal");
                let mut matched = false;
                let cases = map
                    .get("CaseTaskList")
                    .or_else(|| map.get("CaseList"))
                    .or_else(|| map.get("Cases"));
                if let Some(Value::Array(cases)) = cases {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            let cv = self.eval_dynamic_value(
                                cm.get("Case")
                                    .or_else(|| cm.get("Count"))
                                    .or_else(|| cm.get("Value")),
                                ctx,
                                f64::NAN,
                            );
                            let case_cmp = cm
                                .get("CompareType")
                                .and_then(Value::as_str)
                                .unwrap_or(cmp_type);
                            if !cv.is_nan() && compare_values(count, cv, case_cmp)? {
                                if let Some(Value::Array(tl)) = cm.get("TaskList") {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched {
                    if let Some(Value::Array(def_tl)) = map.get("DefaultTaskList") {
                        self.execute_tasks(def_tl, ctx)?;
                    }
                }
            }
            "SwitchCaseByAttackDamageType" => {
                let raw_elem = ctx
                    .damage_meta
                    .as_ref()
                    .and_then(|m| m.get("Element"))
                    .cloned()
                    .unwrap_or_else(|| {
                        self.get_entity(&ctx.caster_id)
                            .map(|e| e.element.clone())
                            .unwrap_or_default()
                    });
                let norm_cur = normalize_element(&raw_elem);
                let mut matched = false;
                let cases = map
                    .get("CaseTaskList")
                    .or_else(|| map.get("CaseList"))
                    .or_else(|| map.get("Cases"));
                if let Some(Value::Array(cases)) = cases {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            let case_dt = cm
                                .get("DamageType")
                                .or_else(|| cm.get("Case"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !case_dt.is_empty() && normalize_element(case_dt) == norm_cur {
                                if let Some(Value::Array(tl)) = cm.get("TaskList") {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched {
                    if let Some(Value::Array(def_tl)) = map.get("DefaultTaskList") {
                        self.execute_tasks(def_tl, ctx)?;
                    }
                }
            }
            "LoopExecuteTaskList"
            | "LoopExecuteTaskListWithInterval" => {
                let count = self
                    .eval_dynamic_value(
                        map.get("MaxLoopCount")
                            .or_else(|| map.get("LoopCount"))
                            .or_else(|| map.get("Count")),
                        ctx,
                        1.0,
                    )
                    .round_ties_even()
                    .max(0.0) as usize;
                let count = count.min(256);
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for _ in 0..count {
                        self.execute_tasks(tl, ctx)?;
                    }
                }
            }
            "ConditionLoopExecuteTaskList"
            | "ConditionLoopExecuteTaskListWithInterval" => {
                let max_iter = self
                    .eval_dynamic_value(map.get("MaxLoopCount"), ctx, 64.0)
                    .round_ties_even()
                    .clamp(1.0, 256.0) as usize;
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for _ in 0..max_iter {
                        self.sync_views_fast();
                        if !eval_predicate(self, map.get("Predicate"), ctx)? {
                            break;
                        }
                        self.execute_tasks(tl, ctx)?;
                    }
                }
            }
            "Retarget" | "GLOABNLLLEL" => {
                let mut use_ctx_opt: Option<ExecutionContext> = None;
                let req_limbo = map
                    .get("IncludeLimbo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let is_random_retarget = map
                    .get("ByRandom")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut matched = if req_limbo && !is_random_retarget && !self.include_limbo {
                    let prev_limbo = self.include_limbo;
                    let prev_phase_limbo = self.include_phase_limbo;
                    self.include_limbo = true;
                    self.include_phase_limbo = true;
                    let res = self.resolve_retarget_matches(map, ctx);
                    self.include_limbo = prev_limbo;
                    self.include_phase_limbo = prev_phase_limbo;
                    res?
                } else {
                    self.resolve_retarget_matches(map, ctx)?
                };
                if matched.is_empty() && req_limbo && !self.include_limbo {
                    let prev_limbo = self.include_limbo;
                    let prev_phase_limbo = self.include_phase_limbo;
                    self.include_limbo = true;
                    self.include_phase_limbo = true;
                    let mut retry_ctx = ctx.clone();
                    if let Some(spec) = retry_ctx.template_param_target_spec.clone() {
                        if retry_ctx.template_param_targets.is_empty() {
                            self.sync_views_fast();
                            let refetched = resolve_target_type(self, Some(spec.as_ref()), &retry_ctx);
                            if !refetched.is_empty() {
                                retry_ctx.template_param_targets = refetched;
                            }
                        }
                    }
                    let retry_res = self.resolve_retarget_matches(map, &mut retry_ctx);
                    self.include_limbo = prev_limbo;
                    self.include_phase_limbo = prev_phase_limbo;
                    matched = retry_res?;
                    use_ctx_opt = Some(retry_ctx);
                }
                if matched.is_empty() {
                    if let Some(Value::Array(fail_tl)) = map.get("FailedTaskList") {
                        if let Some(ref mut uctx) = use_ctx_opt {
                            self.execute_tasks(fail_tl, uctx)?;
                            if uctx.damage_data.is_some() {
                                ctx.damage_data = uctx.damage_data.take();
                            }
                            if uctx.heal_data.is_some() {
                                ctx.heal_data = uctx.heal_data.take();
                            }
                        } else {
                            self.execute_tasks(fail_tl, ctx)?;
                        }
                    }
                } else if let Some(Value::Array(tl)) = map.get("TaskList") {
                    let use_ready_batch = matched.len() > 1 && !self.in_retarget_ready_batch;
                    if use_ready_batch {
                        self.in_retarget_ready_batch = true;
                        self.retarget_deferred_ready.clear();
                    }
                    let mut shared_set_delay_batch =
                        std::mem::take(&mut ctx.set_delay_zero_batch);
                    let mut shared_set_delay_prev_av =
                        std::mem::take(&mut ctx.set_delay_zero_prev_av);
                    let mut loop_res: Result<(), String> = Ok(());
                    for tid in matched {
                        if let Some(ref mut uctx) = use_ctx_opt {
                            let prev_p1 = std::mem::replace(&mut uctx.param_entity_id, Some(tid.clone()));
                            uctx.param_entity_stack.push(prev_p1.clone());
                            let prev_at = std::mem::replace(&mut uctx.ability_target_ids, vec![tid]);
                            uctx.set_delay_zero_batch = std::mem::take(&mut shared_set_delay_batch);
                            uctx.set_delay_zero_prev_av = std::mem::take(&mut shared_set_delay_prev_av);
                            let saved_ld = if uctx.local_dynamics.is_empty() { None } else { Some(uctx.local_dynamics.clone()) };
                            let saved_td = uctx.template_dynamics.clone();
                            let saved_cs = if uctx.custom_strings.is_empty() { None } else { Some(uctx.custom_strings.clone()) };
                            let res = self.execute_tasks(tl, uctx);
                            shared_set_delay_batch = std::mem::take(&mut uctx.set_delay_zero_batch);
                            shared_set_delay_prev_av = std::mem::take(&mut uctx.set_delay_zero_prev_av);
                            uctx.param_entity_stack.pop();
                            uctx.param_entity_id = prev_p1;
                            uctx.ability_target_ids = prev_at;
                            if let Some(p) = saved_ld { uctx.local_dynamics = p; } else if !uctx.local_dynamics.is_empty() { uctx.local_dynamics.clear(); }
                            uctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { uctx.custom_strings = p; } else if !uctx.custom_strings.is_empty() { uctx.custom_strings.clear(); }
                            if let Err(e) = res {
                                loop_res = Err(e);
                                break;
                            }
                            if uctx.damage_data.is_some() {
                                ctx.damage_data = uctx.damage_data.take();
                            }
                            if uctx.heal_data.is_some() {
                                ctx.heal_data = uctx.heal_data.take();
                            }
                        } else {
                            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                            ctx.param_entity_stack.push(prev_p1.clone());
                            let prev_at = std::mem::replace(&mut ctx.ability_target_ids, vec![tid]);
                            ctx.set_delay_zero_batch = std::mem::take(&mut shared_set_delay_batch);
                            ctx.set_delay_zero_prev_av = std::mem::take(&mut shared_set_delay_prev_av);
                            let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                            let saved_td = ctx.template_dynamics.clone();
                            let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                            let res = self.execute_tasks(tl, ctx);
                            shared_set_delay_batch = std::mem::take(&mut ctx.set_delay_zero_batch);
                            shared_set_delay_prev_av = std::mem::take(&mut ctx.set_delay_zero_prev_av);
                            ctx.param_entity_stack.pop();
                            ctx.param_entity_id = prev_p1;
                            ctx.ability_target_ids = prev_at;
                            if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                            ctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                            if let Err(e) = res {
                                loop_res = Err(e);
                                break;
                            }
                        }
                    }
                    ctx.set_delay_zero_batch = shared_set_delay_batch;
                    ctx.set_delay_zero_prev_av = shared_set_delay_prev_av;
                    if use_ready_batch {
                        self.in_retarget_ready_batch = false;
                        let deferred = std::mem::take(&mut self.retarget_deferred_ready);
                        for ename in deferred.into_iter().rev() {
                            if !self.natural_due_names.contains(&ename) {
                                self.ready_queue.retain(|x| x != &ename);
                            }
                            self.notify_entity_ready(&ename, false);
                        }
                    }
                    loop_res?;
                }
            }
            "RetargetList" => {
                self.sync_views_fast();
                let prev_limbo = self.include_limbo;
                if map.get("IncludeLimbo").and_then(Value::as_bool).unwrap_or(false) {
                    self.include_limbo = true;
                }
                let candidates = resolve_target_type(self, map.get("TargetType"), ctx);
                self.include_limbo = prev_limbo;
                let pred = map.get("Predicate");
                let mut matched = Vec::with_capacity(candidates.len());
                for cid in candidates {
                    let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(cid.clone()));
                    ctx.param_entity_stack.push(prev_p1.clone());
                    let r = eval_predicate(self, pred, ctx);
                    ctx.param_entity_stack.pop();
                    ctx.param_entity_id = prev_p1;
                    if r? {
                        matched.push(cid);
                    }
                }
                if matched.is_empty() {
                    if let Some(Value::Array(fail_tl)) = map.get("FailedTaskList") {
                        self.execute_tasks(fail_tl, ctx)?;
                    }
                } else if let Some(Value::Array(tl)) = map.get("TaskList") {
                    let first = matched[0].clone();
                    let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(first));
                    ctx.param_entity_stack.push(prev_p1.clone());
                    let prev_tpt = std::mem::replace(&mut ctx.template_param_targets, matched);
                    let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                    let saved_td = ctx.template_dynamics.clone();
                    let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                    let r = self.execute_tasks(tl, ctx);
                    ctx.param_entity_stack.pop();
                    ctx.param_entity_id = prev_p1;
                    ctx.template_param_targets = prev_tpt;
                    if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                    ctx.template_dynamics = saved_td;
                    if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                    r?;
                }
            }
            "LoopTargetList" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else if !ctx.template_param_targets.is_empty() {
                    ctx.template_param_targets.clone()
                } else {
                    ctx.ability_target_ids.clone()
                };
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for tid in targets {
                        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                        ctx.param_entity_stack.push(prev_p1.clone());
                        let prev_at = std::mem::replace(&mut ctx.ability_target_ids, vec![tid]);
                        let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                        let saved_td = ctx.template_dynamics.clone();
                        let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                        let r = self.execute_tasks(tl, ctx);
                        ctx.param_entity_stack.pop();
                        ctx.param_entity_id = prev_p1;
                        ctx.ability_target_ids = prev_at;
                        if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                        ctx.template_dynamics = saved_td;
                        if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                        r?;
                    }
                }
            }
            "Remodifier" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let mname = str_val(map.get("ModifierName"));
                let mname_opt = if mname.is_empty() { None } else { Some(mname.as_str()) };
                let bf_filter: Vec<String> = map
                    .get("BehaviorFlagFilter")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let pred_filter = map.get("PredicateFilter");
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for tid in targets {
                        let uids = self.modifier_engine.get_owner_modifier_uids(&tid, mname_opt);
                        for uid in uids {
                            let Some((mod_name, mod_flags, mod_status)) = self
                                .modifier_engine
                                .get_modifier(uid)
                                .filter(|m| !m.destroyed)
                                .map(|m| {
                                    (
                                        m.name.clone(),
                                        m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                                        m.status_type.clone(),
                                    )
                                })
                            else {
                                continue;
                            };
                            if !bf_filter.is_empty()
                                && !bf_filter.iter().any(|f| mod_flags.iter().any(|mf| mf == f))
                            {
                                continue;
                            }
                            let mut sub = ctx.clone();
                            sub.modifier_owner_id = Some(tid.clone());
                            sub.modifier_uid = Some(uid);
                            sub.param_entity_id = Some(tid.clone());
                            sub.callback_modifier_name = mod_name;
                            sub.callback_behavior_flags = mod_flags;
                            sub.callback_status_type = mod_status;
                            sub.callback_modifier_uid = Some(uid);
                            if let Some(pf) = pred_filter {
                                if !self.eval_filter_predicate(pf, &sub) {
                                    continue;
                                }
                            }
                            self.execute_tasks(tl, &mut sub)?;
                        }
                    }
                }
            }
            "FireProjectile"
            | "NewFireProjectile"
            | "FireMultiProjectile"
            | "FireMultiProjectiles"
            | "FireWaveProjectile" => {
                if let Some(Value::Array(hit_tasks)) = map.get("OnProjectileHit") {
                    self.execute_tasks(hit_tasks, ctx)?;
                }
                if let Some(Value::Array(on_hit)) = map.get("OnHit") {
                    self.execute_tasks(on_hit, ctx)?;
                }
                if let Some(Value::Array(hit_list)) = map.get("ProjectileOnHitList") {
                    for item in hit_list {
                        if let Some(im) = item.as_object() {
                            if let Some(Value::Array(ht)) = im.get("OnProjectileHit") {
                                self.execute_tasks(ht, ctx)?;
                            }
                            if let Some(Value::Array(oh)) = im.get("OnHit") {
                                self.execute_tasks(oh, ctx)?;
                            }
                        }
                    }
                }
                if let Some(Value::Array(fin_tasks)) = map.get("OnProjectileLifetimeFinish") {
                    self.execute_tasks(fin_tasks, ctx)?;
                }
            }
            "TriggerParallelAbility" => {
                self.exec_trigger_parallel_ability(map, ctx)?;
            }
            "TriggerAbility" => {
                let mut entries: Vec<&serde_json::Map<String, Value>> = Vec::new();
                if let Some(Value::Array(plist)) = map.get("ParallelAbilityList") {
                    for item in plist {
                        if let Some(im) = item.as_object() {
                            entries.push(im);
                        }
                    }
                } else {
                    entries.push(map);
                }
                for entry in entries {
                    let ab_name = str_val(entry.get("AbilityName"));
                    if ab_name.is_empty()
                        || ab_name.ends_with("_Camera")
                        || ab_name.contains("_Camera_")
                    {
                        continue;
                    }
                    self.sync_views_fast();
                    let targets = if let Some(tt_spec) = entry.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        vec![ctx.caster_id.clone()]
                    };
                    let inherent = if let Some(ih_spec) = entry.get("AbilityInherentTargetType") {
                        resolve_target_type(self, Some(ih_spec), ctx)
                    } else {
                        Vec::new()
                    };
                    let is_skill_perform = entry
                        .get("IsSkillPerform")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let caster_is_enemy = self
                        .get_entity(&ctx.caster_id)
                        .is_some_and(|e| e.is_enemy);
                    let all_allies = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|tid| self.get_entity(tid).is_some_and(|e| !e.is_enemy));
                    let all_enemies = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|tid| self.get_entity(tid).is_some_and(|e| e.is_enemy));
                    let skill_tgts = if !ctx.skill_target_ids.is_empty() {
                        ctx.skill_target_ids.clone()
                    } else {
                        ctx.ability_target_ids.clone()
                    };
                    if all_allies {
                        for tid in targets {
                            let mut sub = ExecutionContext::new(tid.clone(), ab_name.clone());
                            sub.ability_target_ids = if !inherent.is_empty() {
                                inherent.clone()
                            } else if is_skill_perform && !skill_tgts.is_empty() {
                                skill_tgts.clone()
                            } else {
                                vec![tid]
                            };
                            sub.skill_target_ids = skill_tgts.clone();
                            sub.attack_target_ids = ctx.attack_target_ids.clone();
                            sub.current_skill_type = ctx.current_skill_type.clone();
                            sub.current_attack_type = ctx.current_attack_type.clone();
                            self.execute_ability(&ab_name, sub, "OnStart")?;
                        }
                    } else if caster_is_enemy && all_enemies {
                        for tid in targets {
                            let mut sub = ExecutionContext::new(tid.clone(), ab_name.clone());
                            sub.ability_target_ids = if !inherent.is_empty() {
                                inherent.clone()
                            } else if tid == ctx.caster_id
                                && is_skill_perform
                                && !ctx.ability_target_ids.is_empty()
                            {
                                ctx.ability_target_ids.clone()
                            } else {
                                vec![tid]
                            };
                            sub.skill_target_ids = skill_tgts.clone();
                            sub.attack_target_ids = ctx.attack_target_ids.clone();
                            sub.current_skill_type = ctx.current_skill_type.clone();
                            sub.current_attack_type = ctx.current_attack_type.clone();
                            self.execute_ability(&ab_name, sub, "OnStart")?;
                        }
                    } else {
                        let mut sub = ExecutionContext::new(ctx.caster_id.clone(), ab_name.clone());
                        sub.ability_target_ids = if !inherent.is_empty() {
                            inherent
                        } else if is_skill_perform && !skill_tgts.is_empty() {
                            skill_tgts.clone()
                        } else {
                            targets
                        };
                        sub.skill_target_ids = skill_tgts;
                        sub.attack_target_ids = ctx.attack_target_ids.clone();
                        sub.current_skill_type = ctx.current_skill_type.clone();
                        sub.current_attack_type = ctx.current_attack_type.clone();
                        self.execute_ability(&ab_name, sub, "OnStart")?;
                    }
                }
            }

            // ==================== Dynamic Value Ops ====================
            "DefineDynamicValue"
            | "SetDynamicValue"
            | "SetDynamicValueInRange" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let mut val = self.eval_dynamic_value(
                    map.get("Value").or_else(|| map.get("ResetValue")),
                    ctx,
                    0.0,
                );
                if t == "RPG.GameCore.SetDynamicValueInRange" {
                    let lo = self.eval_dynamic_value(map.get("Min"), ctx, -1e18);
                    let hi = self.eval_dynamic_value(map.get("Max"), ctx, 1e18);
                    val = val.clamp(lo, hi);
                } else if t == "RPG.GameCore.SetDynamicValue" && val < 0.0 {
                    if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                        if self.non_negative_dynamics.contains(&(tid, kh)) {
                            val = 0.0;
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByAddValue" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let delta = self.eval_dynamic_value(
                    map.get("AddValue").or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                let lo = map.get("Min").map(|v| self.eval_dynamic_value(Some(v), ctx, -1e18));
                let hi = map.get("Max").map(|v| self.eval_dynamic_value(Some(v), ctx, 1e18));
                let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
                if scope == "ContextTaskTemplate"
                    || (scope.is_empty()
                        && ctx
                            .template_dynamics
                            .as_ref()
                            .is_some_and(|td| td.contains_key(&kh)))
                {
                    let cur = self.resolve_hash_value(kh, ctx);
                    let mut nxt = cur + delta;
                    if let Some(min_v) = lo {
                        nxt = nxt.max(min_v);
                    }
                    if let Some(max_v) = hi {
                        nxt = nxt.min(max_v);
                    }
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, nxt);
                    } else {
                        ctx.local_dynamics.insert(kh, nxt);
                    }
                } else {
                    let targets = self.dyn_scope_entities(map, ctx);
                    for tid in targets {
                        let mod_cur = if let Some(uid) = ctx.modifier_uid {
                            if scope == "Modifier" || scope == "ContextModifier" {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.dynamic_values.get(&kh).copied())
                            } else if !matches!(
                                scope,
                                "ContextCaster" | "SummonerEntity" | "TargetEntity"
                            ) {
                                self.modifier_engine.get_modifier(uid).and_then(|m| {
                                    let owner_ok =
                                        !map.contains_key("TargetType") || tid == m.owner_id;
                                    let belongs = owner_ok
                                        && (m.dynamic_values.contains_key(&kh)
                                            || self
                                                .bundle
                                                .lookup_modifier(&m.name, &m.ability_name)
                                                .is_some_and(|def| {
                                                    def.dynamic_float_keys.contains(&kh)
                                                }));
                                    if belongs {
                                        m.dynamic_values.get(&kh).copied()
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let cur = mod_cur
                            .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                            .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                        let mut nxt = cur + delta;
                        if let Some(min_v) = lo {
                            nxt = nxt.max(min_v);
                        }
                        if let Some(max_v) = hi {
                            nxt = nxt.min(max_v);
                        }
                        self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
                    }
                }
            }
            "SetDynamicValueByCountOfBaseType" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let default_spec = serde_json::json!({"Alias": "AllLightTeamIgnoreServant"});
                let tspec = map
                    .get("TargetType")
                    .or_else(|| map.get("ReadTargetType"))
                    .unwrap_or(&default_spec);
                let targets = resolve_target_type(self, Some(tspec), ctx);
                let canon_path = |s: &str| -> String {
                    match s.trim().to_ascii_lowercase().as_str() {
                        "warrior" | "destruction" | "毁灭" => "destruction".to_string(),
                        "rogue" | "hunt" | "巡猎" => "hunt".to_string(),
                        "mage" | "erudition" | "智识" => "erudition".to_string(),
                        "shaman" | "harmony" | "同谐" => "harmony".to_string(),
                        "warlock" | "nihility" | "虚无" => "nihility".to_string(),
                        "knight" | "preservation" | "存护" => "preservation".to_string(),
                        "priest" | "abundance" | "丰饶" => "abundance".to_string(),
                        "memory" | "remembrance" | "记忆" => "remembrance".to_string(),
                        "elation" | "joy" | "欢愉" => "elation".to_string(),
                        other => other.to_string(),
                    }
                };
                let want: Vec<String> = map
                    .get("BaseTypeList")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(canon_path)
                            .collect()
                    })
                    .unwrap_or_default();
                let cnt = targets
                    .iter()
                    .filter(|tid| {
                        self.get_entity(tid).is_some_and(|e| {
                            let bt = canon_path(&e.avatar_base_type);
                            !bt.is_empty() && (want.is_empty() || want.contains(&bt))
                        })
                    })
                    .count() as f64;
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "SetDynamicValueByProperty" | "SetDynamicValueByHPRatio" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = if t == "RPG.GameCore.SetDynamicValueByHPRatio" {
                    "HPRatio"
                } else {
                    map.get("Property")
                        .or_else(|| map.get("Value"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                };
                let is_snap_alias = map
                    .get("ReadTargetType")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("Alias"))
                    .and_then(Value::as_str)
                    == Some("SnapshotPropertyEntity");
                let mut snap_val: Option<f64> = None;
                if is_snap_alias {
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier(uid) {
                            let live_alive = self
                                .get_entity(&m.caster_id)
                                .map(|e| e.current_hp > 0.0)
                                .unwrap_or(false);
                            if !live_alive {
                                if let Some(snap) = &m.caster_snapshot {
                                    snap_val = snap.read_property(prop);
                                }
                            }
                        }
                    }
                }
                let val = if let Some(sv) = snap_val {
                    sv
                } else {
                    let read_tid = if map.contains_key("ReadTargetType") {
                        resolve_target_type(self, map.get("ReadTargetType"), ctx)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| {
                                ctx.modifier_owner_id
                                    .clone()
                                    .unwrap_or_else(|| ctx.caster_id.clone())
                            })
                    } else {
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())
                    };
                    self.read_property_mut(&read_tid, prop)
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByModifierValue" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let mname = resolve_custom_str(map.get("ModifierName"), ctx);
                let vtype = map.get("ValueType").and_then(Value::as_str).unwrap_or("Layer");
                let has_read_target = map.contains_key("ReadTargetType");
                let read_spec = map.get("ReadTargetType").or_else(|| map.get("TargetType"));
                let read_tid = if let Some(spec) = read_spec {
                    resolve_target_type(self, Some(spec), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| {
                            ctx.modifier_owner_id
                                .clone()
                                .unwrap_or_else(|| ctx.caster_id.clone())
                        })
                } else {
                    ctx.modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())
                };
                let ctx_mod_val = ctx.modifier_uid.and_then(|u| {
                    let m = self.modifier_engine.get_modifier(u)?;
                    if (mname.is_empty() || m.name == mname)
                        && (!has_read_target || m.owner_id == read_tid)
                    {
                        Some(m.read_value(vtype))
                    } else {
                        None
                    }
                });
                let val = ctx_mod_val
                    .or_else(|| {
                        // A halo sub-modifier often reads a stack counter from its
                        // parent halo (which lives on the caster, not on this
                        // sub-modifier's owner). Prefer an explicitly named/read
                        // target, then the parent link recorded at attachment.
                        if !has_read_target {
                            if let Some(parent_uid) = ctx
                                .modifier_uid
                                .and_then(|u| self.modifier_engine.get_modifier(u))
                                .and_then(|m| m.halo_parent_uid)
                            {
                                if let Some(parent) = self.modifier_engine.get_modifier(parent_uid) {
                                    if !parent.destroyed
                                        && (mname.is_empty() || parent.name == mname)
                                    {
                                        return Some(parent.read_value(vtype));
                                    }
                                }
                            }
                        }
                        None
                    })
                    .or_else(|| self.read_modifier_value(&read_tid, &mname, vtype, ctx.modifier_uid))
                    .unwrap_or(0.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByDelayCumulate" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                self.write_dynamic_scoped(map, ctx, kh, self.current_av)?;
            }
            "SetDynamicValueByBPChange" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = match map.get("ValueType").and_then(Value::as_str) {
                    Some("AbsDelta") => ctx.change_value.abs(),
                    Some("UnclampedDelta") | Some("RawDelta") => ctx.change_raw_delta,
                    _ => ctx.change_value,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByCurrentBP" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = match map.get("ValueType").and_then(Value::as_str) {
                    Some("Dirty") => 0.0,
                    _ => self.sp.current_sp as f64,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByMaxBP" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = self.sp.max_sp as f64;
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByHardLevelProperty" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = map
                    .get("Property")
                    .and_then(Value::as_str)
                    .unwrap_or("HPRatio");
                let val = self.hard_level_ratios.get(prop).copied().unwrap_or(1.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueBySkillProperty" => {
                // 对齐 `dynamic_ops.py::_op_set_dynamic_value_by_skill_property`：
                // 从读目标单位指定 SkillTriggerKey 的技能行读取属性（常见为 BPNeed/SPNeed），
                // 再叠加 `skill_property_overrides` 的 Set/Mul/Add。
                self.sync_views_fast();
                let read_tid = if map.contains_key("ReadTargetType") {
                    resolve_target_type(self, map.get("ReadTargetType"), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| ctx.caster_id.clone())
                } else {
                    ctx.caster_id.clone()
                };
                let sk_key = str_val(
                    map.get("SkillTriggerKey")
                        .or_else(|| map.get("SkillName")),
                );
                let prop_type = str_val(map.get("PropertyType"));
                let mut val = 0.0f64;
                if let Some(row) = self
                    .entity_skill_props
                    .get(&(read_tid.clone(), sk_key.clone()))
                {
                    if let Some(v) = row.get(&prop_type) {
                        val = *v;
                    }
                }
                if matches!(prop_type.as_str(), "BPNeed" | "BPAdd" | "SPBase") && val < 0.0 {
                    val = 0.0;
                }
                if prop_type == "SPNeed" {
                    if let Some(&ov_sp) = self
                        .skill_row_sp_need_overrides
                        .get(&(read_tid.clone(), sk_key.clone()))
                    {
                        val = ov_sp;
                    } else if sk_key == "Skill03" {
                        if let Some(&ov_sp) = self.character_row_sp_need_overrides.get(&read_tid) {
                            val = ov_sp;
                        }
                    }
                }
                if let Some(ovs) = self.skill_property_overrides.get(&read_tid) {
                    for ov in ovs {
                        if ov.property_type == prop_type
                            && (ov.skill_name.is_empty() || ov.skill_name == sk_key)
                        {
                            val = match ov.operator_type.as_str() {
                                "Mul" => val * ov.value,
                                "Add" => val + ov.value,
                                _ => ov.value,
                            };
                        }
                    }
                }
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }

            // ==================== Modifier Ops ====================
            "AddModifier" => {
                self.sync_views_fast();
                let ref_name = str_val(map.get("ReferenceModifierName"));
                let mut mod_name = resolve_custom_str(map.get("ModifierName"), ctx);
                if mod_name.is_empty() {
                    mod_name = ref_name.clone();
                }
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let life_time = map
                    .get("LifeTime")
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0));
                let count = map
                    .get("Count")
                    .or_else(|| map.get("LayerAddWhenStack"))
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0).round_ties_even() as i32);
                let max_layer = map
                    .get("MaxLayer")
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0).round_ties_even() as i32);
                let is_layer_add = map.contains_key("LayerAddWhenStack");

                let mut resolved_dyn = FxHashMap::default();
                if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
                    for (dk, dv) in dmap {
                        let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                        resolved_dyn.insert(dh, self.eval_dynamic_value(Some(dv), ctx, 0.0));
                    }
                }
                let mut custom_strings = FxHashMap::default();
                if let Some(Value::Object(smap)) = map.get("DynamicStrings") {
                    for (sk, sv) in smap {
                        custom_strings.insert(sk.clone(), resolve_custom_str(Some(sv), ctx));
                    }
                }

                let inherit = map.get("InheritCaster").and_then(Value::as_str).unwrap_or("");
                let alive_only = map.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true);
                let chance_val = map
                    .get("Chance")
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0));
                let has_success_tasks = map
                    .get("SuccessTaskList")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                let has_fail_tasks = map
                    .get("FailTaskList")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                for tid in targets {
                    if alive_only && tid != "__LEVEL__" && tid != "__LIGHT_TEAM__" {
                        let alive = self.get_entity(&tid).is_some_and(|e| {
                            (e.current_hp > 0.0 || e.is_infinite_hp || e.in_servant_init)
                                && !e.vm_limbo_pending
                        });
                        if !alive {
                            continue;
                        }
                    }
                    let prev_caster = if inherit == "TargetSelf" {
                        Some(std::mem::replace(&mut ctx.caster_id, tid.clone()))
                    } else if inherit == "CasterSelf" {
                        ctx.modifier_owner_id
                            .clone()
                            .map(|oid| std::mem::replace(&mut ctx.caster_id, oid))
                    } else {
                        None
                    };
                    let mut hit_ok = true;
                    let mut oracle_consumed = false;
                    if let Some(c) = chance_val {
                        if c <= 0.0 {
                            hit_ok = false;
                        } else {
                            let caster_is_enemy = self.get_entity(&ctx.caster_id).map(|e| e.is_enemy);
                            let tgt_is_enemy = self.get_entity(&tid).map(|e| e.is_enemy);
                            if let (Some(c_enemy), Some(t_enemy)) = (caster_is_enemy, tgt_is_enemy) {
                                if c_enemy && !t_enemy {
                                    if self.oracle.v2_modifier_oracle_enabled {
                                        hit_ok = self.check_v2_modifier_oracle(&ctx.caster_id, &tid, &mod_name, &ctx.ability_name);
                                        oracle_consumed = hit_ok;
                                    } else {
                                        let eff_res = self.calculate_entity_stat(&tid, StatType::EffectRes, false, None);
                                        let atk_ehr = self
                                            .get_entity(&ctx.caster_id)
                                            .map(|e| e.base_effect_hit_rate)
                                            .unwrap_or(0.0);
                                        if c * (1.0 + atk_ehr) * (1.0 - eff_res).max(0.0) < 0.5 {
                                            hit_ok = false;
                                        }
                                    }
                                } else if t_enemy {
                                    let atk_ehr = self.calculate_entity_stat(&ctx.caster_id, StatType::Ehr, false, None);
                                    let eff_res = self.calculate_entity_stat(&tid, StatType::EffectRes, false, None);
                                    let eff_prob = c * (1.0 + atk_ehr) * (1.0 - eff_res).max(0.0);
                                    if eff_prob <= 1e-9 {
                                        hit_ok = false;
                                    } else if eff_prob < 1.0 - 1e-9 {
                                        if self.oracle.v2_modifier_oracle_enabled {
                                            hit_ok = self.check_v2_modifier_oracle(&ctx.caster_id, &tid, &mod_name, &ctx.ability_name);
                                            oracle_consumed = hit_ok;
                                        } else if has_success_tasks || has_fail_tasks {
                                            hit_ok = eff_prob >= 0.5;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let add_res = if hit_ok {
                        self.add_modifier_with_lifecycle(
                            &tid,
                            &mod_name,
                            &ref_name,
                            life_time,
                            count,
                            max_layer,
                            is_layer_add,
                            None,
                            false,
                            resolved_dyn.clone(),
                            custom_strings.clone(),
                            ctx,
                        )
                    } else {
                        Ok(None)
                    };
                    let add_caster = if prev_caster.is_some() {
                        Some(std::mem::replace(&mut ctx.caster_id, prev_caster.unwrap()))
                    } else {
                        None
                    };
                    let succeeded = add_res?.is_some();
                    if succeeded {
                        if self.oracle.v2_modifier_oracle_enabled && !oracle_consumed {
                            let eff_c = add_caster.as_deref().unwrap_or(&ctx.caster_id);
                            if !self.oracle.v2_modifier_timeline.borrow().is_empty() {
                                self.consume_v2_mod_applied(eff_c, &tid, &mod_name);
                            } else {
                                let _ = self.check_v2_modifier_oracle(eff_c, &tid, &mod_name, &ctx.ability_name);
                            }
                        }
                        if let Some(Value::Array(st)) = map.get("SuccessTaskList") {
                            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                            let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                            let saved_td = ctx.template_dynamics.clone();
                            let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                            let r = self.execute_tasks(st, ctx);
                            ctx.param_entity_id = prev_p1;
                            if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                            ctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                            r?;
                        }
                    } else if let Some(Value::Array(ft)) = map.get("FailTaskList") {
                        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                        let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                        let saved_td = ctx.template_dynamics.clone();
                        let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                        let r = self.execute_tasks(ft, ctx);
                        ctx.param_entity_id = prev_p1;
                        if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                        ctx.template_dynamics = saved_td;
                        if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                        r?;
                    }
                }
            }
            "DefineHPSharedGroup" => {
                self.sync_views_fast();
                let mains = resolve_target_type(self, map.get("MainTarget"), ctx);
                let subs = resolve_target_type(self, map.get("SubTargets"), ctx);
                if let Some(main_id) = mains.first().cloned() {
                    let valid_subs: Vec<String> = subs
                        .into_iter()
                        .filter(|sid| !sid.is_empty() && sid != &main_id)
                        .collect();
                    for sid in &valid_subs {
                        self.hp_shared_groups.insert(sid.clone(), main_id.clone());
                    }
                    for sid in &valid_subs {
                        let mut s_ctx = ExecutionContext::new(sid.clone(), "");
                        s_ctx.param_entity_id = Some(main_id.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(sid), &mut s_ctx)?;
                    }
                    for sid in &valid_subs {
                        let mut m_ctx = ExecutionContext::new(main_id.clone(), "");
                        m_ctx.param_entity_id = Some(sid.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(&main_id), &mut m_ctx)?;
                    }
                    self.sync_hp_shared_subtargets(&main_id);
                }
            }
            "ClearHPSharedGroup" => {
                self.sync_views_fast();
                let mains = resolve_target_type(self, map.get("MainTarget"), ctx);
                if !mains.is_empty() {
                    self.hp_shared_groups
                        .retain(|sid, mid| !mains.contains(mid) && !mains.contains(sid));
                }
            }
            "RemoveModifier" => {
                self.sync_views_fast();
                let mod_name = resolve_custom_str(map.get("ModifierName"), ctx);
                let only_caster = map
                    .get("OnlyRemoveCasterAdded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let prev_limbo = self.include_limbo;
                let prev_phase_limbo = self.include_phase_limbo;
                self.include_limbo = true;
                self.include_phase_limbo = true;
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                self.include_limbo = prev_limbo;
                self.include_phase_limbo = prev_phase_limbo;
                if mod_name == "ParamModifier" {
                    if let Some(cb_uid) = ctx.callback_modifier_uid {
                        let should_destroy = self
                            .modifier_engine
                            .get_modifier(cb_uid)
                            .is_some_and(|m| {
                                (!map.contains_key("TargetType")
                                    || targets.iter().any(|t| t == &m.owner_id))
                                    && (!only_caster || m.caster_id == ctx.caster_id)
                            });
                        if should_destroy {
                            self.destroy_modifier_with_lifecycle(cb_uid)?;
                        }
                        return Ok(());
                    }
                }
                for tid in targets {
                    let uids: Vec<u64> = self
                        .modifier_engine
                        .owner_modifier_uids_slice(&tid, Some(&mod_name))
                        .iter()
                        .copied()
                        .filter(|&uid| {
                            self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                                !only_caster || m.caster_id == ctx.caster_id
                            })
                        })
                        .collect();
                    for uid in uids {
                        self.destroy_modifier_with_lifecycle(uid)?;
                    }
                }
            }
            "RemoveSelfModifier" => {
                if let Some(uid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        for (&k, &v) in &m.dynamic_values {
                            ctx.local_dynamics.entry(k).or_insert(v);
                        }
                    }
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
            "SetBpFeature" => {
                self.sync_views_fast();
                let mod_name = {
                    let s = str_val(
                        map.get("SpecialBpFeature")
                            .and_then(Value::as_object)
                            .and_then(|o| o.get("ModifierName")),
                    );
                    if s.is_empty() {
                        str_val(map.get("ModifierName"))
                    } else {
                        s
                    }
                };
                if !mod_name.is_empty() {
                    let targets: Vec<String> = if let Some(tt_spec) = map.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        let owner = ctx
                            .modifier_owner_id
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(ctx.caster_id.as_str());
                        if owner.is_empty() {
                            Vec::new()
                        } else {
                            vec![owner.to_string()]
                        }
                    };
                    for tid in targets {
                        let mut add_ctx = ctx.clone();
                        add_ctx.ability_target_ids = vec![tid.clone()];
                        let _ = self.add_modifier_with_lifecycle(
                            &tid,
                            &mod_name,
                            &mod_name,
                            None,
                            None,
                            None,
                            false,
                            None,
                            false,
                            FxHashMap::default(),
                            FxHashMap::default(),
                            &add_ctx,
                        )?;
                    }
                }
            }
            "RemoveBpFeature" => {
                // Special BP modes are represented by a named feature modifier on
                // the ability owner. Tearing the feature down executes the same
                // modifier lifecycle (OnDestroy, halo cascade) as a normal removal.
                self.sync_views_fast();
                let mod_name = str_val(
                    map.get("ModifierNameOfSpeicalBp")
                        .or_else(|| map.get("ModifierNameOfSpecialBp"))
                        .or_else(|| map.get("ModifierName")),
                );
                if !mod_name.is_empty() {
                    let targets: Vec<String> = if let Some(tt_spec) = map.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        let mut ids = Vec::new();
                        for id in [
                            ctx.modifier_owner_id.as_deref().unwrap_or(""),
                            ctx.caster_id.as_str(),
                        ] {
                            if !id.is_empty() && !ids.iter().any(|x| x == id) {
                                ids.push(id.to_string());
                            }
                        }
                        ids
                    };
                    for tid in targets {
                        let uids: Vec<u64> = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, Some(&mod_name));
                        for uid in uids {
                            self.destroy_modifier_with_lifecycle(uid)?;
                        }
                    }
                }
            }
            "InfectModifier" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if !targets.is_empty() {
                    let infect_type = map
                        .get("InfectType")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let use_param = map
                        .get("UseParamModifierToInfect")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut to_infect: Vec<(
                        String,
                        String,
                        String,
                        String,
                        Option<f64>,
                        i32,
                        FxHashMap<i32, f64>,
                        FxHashMap<String, String>,
                    )> = Vec::new();
                    if use_param {
                        if let Some(cb_uid) = ctx.callback_modifier_uid {
                            if let Some(m) = self
                                .modifier_engine
                                .get_modifier(cb_uid)
                                .filter(|m| !m.destroyed)
                            {
                                to_infect.push((
                                    m.owner_id.clone(),
                                    m.caster_id.clone(),
                                    m.name.clone(),
                                    m.ability_name.clone(),
                                    m.life_time,
                                    m.layer,
                                    m.dynamic_values.clone(),
                                    m.custom_strings.clone(),
                                ));
                            }
                        }
                    } else {
                        let sources = resolve_target_type(self, map.get("SourceType"), ctx);
                        let want_name = str_val(map.get("ModifierName"));
                        let want_st = map
                            .get("StatusType")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let st_list: Vec<String> = map
                            .get("StatusTypeListFilter")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        for sid in sources {
                            let uids = self.modifier_engine.get_owner_modifier_uids(&sid, None);
                            for uid in uids {
                                let Some(m) = self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .filter(|m| !m.destroyed)
                                else {
                                    continue;
                                };
                                if !want_name.is_empty() && m.name != want_name {
                                    continue;
                                }
                                if !want_st.is_empty() && m.status_type != want_st {
                                    continue;
                                }
                                if !st_list.is_empty()
                                    && !st_list.iter().any(|s| s == &m.status_type)
                                {
                                    continue;
                                }
                                to_infect.push((
                                    sid.clone(),
                                    m.caster_id.clone(),
                                    m.name.clone(),
                                    m.ability_name.clone(),
                                    m.life_time,
                                    m.layer,
                                    m.dynamic_values.clone(),
                                    m.custom_strings.clone(),
                                ));
                            }
                        }
                    }
                    for (src_owner, caster_id, mod_name, ab_name, life_time, layer, dyn_vals, cstrings) in to_infect {
                        for tid in &targets {
                            if tid == &src_owner {
                                continue;
                            }
                            if infect_type == "Override" {
                                let rem_uids = self
                                    .modifier_engine
                                    .get_owner_modifier_uids(tid, Some(&mod_name));
                                for ruid in rem_uids {
                                    self.destroy_modifier_with_lifecycle(ruid)?;
                                }
                            }
                            let mut add_ctx = ExecutionContext::new(caster_id.clone(), ab_name.clone());
                            add_ctx.ability_target_ids = vec![tid.clone()];
                            self.add_modifier_with_lifecycle(
                                tid,
                                &mod_name,
                                "",
                                life_time,
                                Some(layer),
                                None,
                                false,
                                None,
                                false,
                                dyn_vals.clone(),
                                cstrings.clone(),
                                &add_ctx,
                            )?;
                        }
                    }
                }
            }
            "StackProperty" | "ModifyProperty" => {
                let prop_name = map.get("Property").and_then(Value::as_str).unwrap_or("");
                let val = self.eval_dynamic_value(
                    map.get("ModifyValue")
                        .or_else(|| map.get("PropertyValue"))
                        .or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                if t == "RPG.GameCore.ModifyProperty" && prop_name == "CurExtraSpecialSP" {
                    self.sync_views_fast();
                    let targets = if let Some(tt_spec) = map.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    };
                    let mfunc = map
                        .get("ModifyFunction")
                        .and_then(Value::as_str)
                        .unwrap_or("Add");
                    for tid in targets {
                        if tid.is_empty() || tid == "__LEVEL__" {
                            continue;
                        }
                        let Some(cur_val) = self.get_entity(&tid).map(|e| e.extra_special_sp) else {
                            continue;
                        };
                        let raw_nxt = match mfunc {
                            "Set" => val,
                            "Sub" | "Minus" => cur_val - val,
                            _ => cur_val + val,
                        };
                        let max_extra = self
                            .modifier_engine
                            .get_modifier_property_sum(&tid, "MaxExtraSpecialSP");
                        let nxt = if max_extra > 0.0 {
                            raw_nxt.clamp(0.0, max_extra)
                        } else {
                            raw_nxt.max(0.0)
                        };
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.extra_special_sp = nxt;
                        }
                        self.check_property_changes(Some(&tid))?;
                    }
                    return Ok(());
                }
                let is_refresh = map.get("IsRefresh").and_then(Value::as_bool).unwrap_or(false)
                    || t == "RPG.GameCore.ModifyProperty";
                let is_convert = prop_name.ends_with("Convert");
                if let Some(uid) = ctx.modifier_uid {
                    let is_deferred = self.deferred_hp_sync_uids.contains(&uid);
                    let owner_opt = self
                        .modifier_engine
                        .get_modifier(uid)
                        .map(|m| m.owner_id.clone());
                    if t == "RPG.GameCore.StackProperty"
                        && map.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true)
                    {
                        if let Some(oid) = owner_opt.as_deref() {
                            if oid != "__LEVEL__"
                                && oid != "__LIGHT_TEAM__"
                                && self.get_entity(oid).is_some_and(|e| e.vm_limbo_pending)
                            {
                                return Ok(());
                            }
                        }
                    }
                    let old_max = if !is_deferred && is_max_hp_affecting_prop(prop_name) {
                        owner_opt
                            .as_deref()
                            .map(|oid| self.calculate_entity_stat(oid, StatType::MaxHpPercent, false, None))
                    } else {
                        None
                    };
                    self.modifier_engine
                        .stack_property(uid, prop_name, val, is_convert, is_refresh);
                    if !is_deferred {
                        if let Some(oid) = owner_opt {
                            if prop_name == "DirtyHPRatio" {
                                self.recompute_dirty_hp_ratio(&oid)?;
                            } else if prop_name == "SpeedOverride" {
                                let cur_val = self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.properties.get("SpeedOverride").copied())
                                    .unwrap_or(val);
                                self.apply_speed_override_side_effect(&oid, cur_val);
                            } else if prop_name == "BaseSpeed" {
                                self.recompute_countdown_base_speed(&oid);
                            }
                            if let Some(om) = old_max {
                                self.sync_entity_hp_after_max_hp_change(&oid, om, false);
                            }
                            self.check_property_changes(Some(&oid))?;
                        }
                    }
                }
            }
            "SetModifierDynamicValue" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = self.eval_dynamic_value(
                    map.get("NewValue").or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Set");
                let mod_name = resolve_custom_str(map.get("ModifierName"), ctx);
                let mut target_uids: Vec<u64> = Vec::new();
                if !mod_name.is_empty() {
                    self.sync_views_fast();
                    let targets = if let Some(tt_spec) = map.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    };
                    for tid in targets {
                        target_uids.extend(
                            self.modifier_engine
                                .get_owner_modifier_uids(&tid, Some(&mod_name)),
                        );
                    }
                } else if let Some(uid) = ctx.modifier_uid {
                    target_uids.push(uid);
                }
                for uid in target_uids {
                    let old_val = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.dynamic_values.get(&kh).copied())
                        .unwrap_or(0.0);
                    let new_val = match mfunc {
                        "Add" => old_val + val,
                        "Sub" | "Minus" => old_val - val,
                        "Multiply" | "Mul" => old_val * val,
                        "MaxSet" => old_val.max(val),
                        "MinSet" => old_val.min(val),
                        _ => val,
                    };
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.dynamic_values.insert(kh, new_val);
                    }
                    if (new_val - old_val).abs() > 1e-12 {
                        self.check_dynamic_value_changes(None, Some(uid), kh, old_val, new_val)?;
                    }
                }
            }
            "HitDamageSplit" => {
                if ctx.damage_data.is_some() && !self.hit_damage_split_stack.is_empty() {
                    let owner_id = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    let raw_targets = resolve_target_type(self, map.get("SplitTarget"), ctx);
                    let mut split_targets: Vec<String> = Vec::new();
                    for st_id in raw_targets {
                        if st_id.is_empty() || st_id == "__LEVEL__" || st_id == owner_id {
                            continue;
                        }
                        let alive = self.get_entity(&st_id).is_some_and(|e| {
                            e.current_hp > 0.0 || e.is_infinite_hp
                        });
                        if alive && !split_targets.contains(&st_id) {
                            split_targets.push(st_id);
                        }
                    }
                    if !split_targets.is_empty() {
                        let self_ratio = self
                            .eval_dynamic_value(map.get("SelfSplitRatio"), ctx, 1.0)
                            .max(0.0);
                        let target_ratio = self
                            .eval_dynamic_value(map.get("TargetSplitRatio"), ctx, 0.0)
                            .max(0.0);
                        if let Some(top) = self.hit_damage_split_stack.last_mut() {
                            top.0 *= self_ratio;
                            top.1.push((split_targets, target_ratio));
                        }
                    }
                }
            }
            "ModifyDamageData" => {
                // Legacy Property/DamageProperty + Value schema (synthetic tests)
                if let Some(field) = map
                    .get("Property")
                    .or_else(|| map.get("DamageProperty"))
                    .and_then(Value::as_str)
                {
                    let val = self.eval_dynamic_value(map.get("Value"), ctx, 0.0);
                    let op = map.get("ModifyType").and_then(Value::as_str).unwrap_or("Add");
                    if let Some(dd) = ctx.damage_data.as_mut() {
                        let cur = dd.get(field).copied().unwrap_or(0.0);
                        let nxt = match op {
                            "Set" | "Replace" => val,
                            "Multiply" => cur * val,
                            _ => cur + val,
                        };
                        dd.insert(field.to_string(), nxt);
                    }
                } else if ctx.damage_data.is_some() {
                    // Official ConfigAbility top-level key schema (1-to-1 with modifier_ops.py)
                    let mut updates: Vec<(String, f64, bool)> = Vec::new();
                    for (k, v) in map {
                        if matches!(k.as_str(), "$type" | "TargetType") {
                            continue;
                        }
                        if !matches!(v, Value::Number(_) | Value::Bool(_) | Value::Object(_)) {
                            continue;
                        }
                        let val = self.eval_dynamic_value(Some(v), ctx, 0.0);
                        let is_set = matches!(
                            k.as_str(),
                            "AttackData_ConstFinalDamage"
                                | "AttackData_ElationPointNum"
                                | "AttackData_EnableElationPointMultiplier"
                                | "Attacker_FixedCriticalChance"
                                | "AttackData_ForceCritical"
                        );
                        updates.push((k.clone(), val, is_set));
                    }
                    if let Some(dd) = ctx.damage_data.as_mut() {
                        for (k, val, is_set) in updates {
                            if is_set {
                                dd.insert(k, val);
                            } else {
                                *dd.entry(k).or_insert(0.0) += val;
                            }
                        }
                    }
                }
            }
            "ModifyHealData" => {
                if let Some(field) = map.get("Property").and_then(Value::as_str) {
                    let val = self.eval_dynamic_value(map.get("Value"), ctx, 0.0);
                    let target_key = if field == "Healer_HealRatio" {
                        "HealRatioAdded"
                    } else {
                        field
                    };
                    if let Some(hd) = ctx.heal_data.as_mut() {
                        *hd.entry(target_key.to_string()).or_insert(0.0) += val;
                    }
                } else {
                    let mut updates: Vec<(String, f64)> = Vec::new();
                    for (k, v) in map {
                        if k == "$type" || k == "TargetType" {
                            continue;
                        }
                        if v.is_number() || v.is_boolean() || v.is_object() {
                            let val = self.eval_dynamic_value(Some(v), ctx, 0.0);
                            let target_key = if k == "Healer_HealRatio" {
                                "HealRatioAdded".to_string()
                            } else {
                                k.clone()
                            };
                            updates.push((target_key, val));
                        }
                    }
                    if let Some(hd) = ctx.heal_data.as_mut() {
                        for (k, val) in updates {
                            *hd.entry(k).or_insert(0.0) += val;
                        }
                    }
                }
            }

            // ==================== Turn / Resource Ops ====================
            "ModifyActionDelay" => {
                self.sync_views_fast();
                let targets: Vec<String> = resolve_target_type(self, map.get("TargetType"), ctx)
                    .into_iter()
                    .filter(|tid| {
                        !self.get_entity(tid).is_some_and(|e| {
                            !e.action_state_false_keys.is_empty()
                                || (e.action_delay_locked
                                    && !e.action_delay_lock_whitelist.contains(&ctx.caster_id))
                        })
                    })
                    .collect();
                let has_add_norm = map.get("AddNormalizedValue").is_some()
                    || map.get("NormalizedValue").is_some();
                let has_add_val = !has_add_norm && map.get("AddValue").is_some();
                let delta = self.eval_dynamic_value(
                    map.get("AddNormalizedValue")
                        .or_else(|| map.get("NormalizedValue"))
                        .or_else(|| map.get("AddValue"))
                        .or_else(|| map.get("DelayValue"))
                        .or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                let pre_rq_rank: FxHashMap<String, usize> = self
                    .ready_queue
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (n.clone(), i))
                    .collect();
                let mut batch_prev_av: FxHashMap<String, f64> = FxHashMap::default();
                for tid in &targets {
                    let spd = self.calculate_entity_stat(tid, StatType::Speed, false, None);
                    let old_dist = self
                        .get_entity(tid)
                        .map(|e| e.distance_remaining)
                        .unwrap_or(0.0);
                    let old_av = if spd > 0.0 { old_dist / spd } else { 0.0 };
                    let is_cur_turn = self.current_turn_entity.as_deref() == Some(tid.as_str());
                    if has_add_val {
                        if spd <= 0.0 {
                            continue;
                        }
                        if delta < 0.0 {
                            batch_prev_av.insert(tid.clone(), old_av);
                        }
                        if is_cur_turn
                            && self.turn_primary_action_done
                            && self.get_entity(tid).is_some_and(|e| {
                                !e.is_enemy && e.distance_remaining <= 1e-6
                            })
                        {
                            let base_d = self.pending_turn_reset_distance.unwrap_or(10000.0);
                            self.pending_turn_reset_distance =
                                Some((base_d + delta * 10.0 * spd).max(0.0));
                            continue;
                        }
                        let new_dist = (old_dist + delta * 10.0 * spd).max(0.0);
                        if let Some(e) = self.get_entity_mut(tid) {
                            e.distance_remaining = new_dist;
                        }
                        if !is_cur_turn {
                            if new_dist <= 1e-6 {
                                self.notify_entity_ready(tid, true);
                            } else {
                                self.ready_queue.retain(|n| n != tid);
                                self.natural_due_names.remove(tid);
                            }
                        }
                        continue;
                    }
                    if delta > -1.0 + 1e-6 && delta < 0.0 {
                        batch_prev_av.insert(tid.clone(), old_av);
                    }
                    if delta <= -1.0 + 1e-6 && !self.in_retarget_ready_batch {
                        if is_cur_turn {
                            self.pending_turn_reset_distance = Some(0.0);
                        }
                        if let Some(e) = self.get_entity_mut(tid) {
                            e.distance_remaining = 0.0;
                        }
                        self.notify_entity_ready(tid, !is_cur_turn);
                        continue;
                    }
                    if delta.abs() <= 1e-9 {
                        if !self.in_retarget_ready_batch
                            && old_dist <= 1e-6
                            && self.ready_queue.iter().any(|n| n == tid)
                            && !self.natural_due_names.contains(tid)
                        {
                            self.ready_queue.retain(|n| n != tid);
                            self.notify_entity_ready(tid, false);
                        }
                        continue;
                    }
                    if is_cur_turn
                        && self.turn_primary_action_done
                        && self.get_entity(tid).is_some_and(|e| {
                            !e.is_enemy && e.distance_remaining <= 1e-6
                        })
                    {
                        let base_d = self.pending_turn_reset_distance.unwrap_or(10000.0);
                        let next_d = (base_d + delta * 10000.0).max(0.0);
                        self.pending_turn_reset_distance = Some(next_d);
                        continue;
                    }
                    let (became_ready, pushed_back) = if let Some(e) = self.get_entity_mut(tid) {
                        if delta < 0.0 {
                            e.advance_action(-delta);
                        } else if delta > 0.0 {
                            e.delay_action(delta);
                        }
                        (
                            e.distance_remaining <= 1e-6 && delta < 0.0,
                            e.distance_remaining > 1e-6 && delta > 0.0,
                        )
                    } else {
                        (false, false)
                    };
                    if !is_cur_turn {
                        if became_ready {
                            self.notify_entity_ready(tid, false);
                        } else if pushed_back {
                            self.ready_queue.retain(|n| n != tid);
                            self.natural_due_names.remove(tid);
                        }
                    }
                }
                if targets.len() > 1 && batch_prev_av.len() >= 2 {
                    let mut batch_ready: Vec<String> = self
                        .ready_queue
                        .iter()
                        .filter(|n| {
                            batch_prev_av.contains_key(*n) && !self.natural_due_names.contains(*n)
                        })
                        .cloned()
                        .collect();
                    if batch_ready.len() >= 2 {
                        if let Some(first_idx) = self
                            .ready_queue
                            .iter()
                            .position(|n| batch_ready.contains(n))
                        {
                            let batch_set: FxHashSet<String> =
                                batch_ready.iter().cloned().collect();
                            let mut sort_keys: FxHashMap<String, (u8, usize, i64, i64, usize)> =
                                FxHashMap::default();
                            for name in &batch_ready {
                                let in_pre = if pre_rq_rank.contains_key(name) { 0u8 } else { 1u8 };
                                let pre_r = pre_rq_rank.get(name).copied().unwrap_or(0);
                                let prev_av_q = (batch_prev_av.get(name).copied().unwrap_or(0.0)
                                    * 10000.0)
                                    .round() as i64;
                                let spd_q = (self.calculate_entity_stat(
                                    name,
                                    StatType::Speed,
                                    false,
                                    None,
                                ) * 10000.0)
                                    .round() as i64;
                                let pos = self
                                    .entities
                                    .iter()
                                    .position(|e| e.name == *name)
                                    .unwrap_or(usize::MAX);
                                sort_keys.insert(name.clone(), (in_pre, pre_r, prev_av_q, -spd_q, pos));
                            }
                            batch_ready.sort_by_key(|n| sort_keys[n]);
                            let mut new_rq: Vec<String> = Vec::with_capacity(self.ready_queue.len());
                            for n in &self.ready_queue[..first_idx] {
                                if !batch_set.contains(n) {
                                    new_rq.push(n.clone());
                                }
                            }
                            new_rq.extend(batch_ready);
                            for n in &self.ready_queue[first_idx..] {
                                if !batch_set.contains(n) {
                                    new_rq.push(n.clone());
                                }
                            }
                            self.ready_queue = new_rq;
                        }
                    }
                }
            }
            "ModifyCurrentSkillDelayCost" => {
                let ratio = self.eval_dynamic_value(
                    map.get("NormalizedValue")
                        .or_else(|| map.get("AddNormalizedValue"))
                        .or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let base = self.pending_turn_reset_distance.unwrap_or(10000.0);
                let next_dist = match mfunc {
                    "Set" => (ratio * 10000.0).max(0.0),
                    "Mul" => (base * ratio).max(0.0),
                    _ => (base + ratio * 10000.0).max(0.0),
                };
                self.pending_turn_reset_distance = Some(next_dist);
                if let Some(cur_name) = self.current_turn_entity.clone() {
                    if let Some(e) = self.get_entity_mut(&cur_name) {
                        if e.skip_reset_dist_on_turn_end {
                            e.skip_reset_dist_on_turn_end = false;
                        }
                    }
                }
                if next_dist <= 1e-6 {
                    self.pending_turn_immediate_jump = true;
                }
                if self.diag.trace_enabled {
                    self.diag.delay_diag.push((
                        self.current_av,
                        self.current_turn_entity.clone().unwrap_or_default(),
                        base,
                        next_dist,
                        format!("mod_delay_cost({:.2}->{:.1})", ratio, next_dist),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        self.ready_queue.clone(),
                    ));
                }
            }
            "ResetActionDelay" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let ratio = self.eval_dynamic_value(
                    map.get("NormalizedValue").or_else(|| map.get("Value")),
                    ctx,
                    1.0,
                );
                let skip_turn = map
                    .get("SkipTargetTurn")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.distance_remaining = (ratio * 10000.0).max(0.0);
                    }
                    // Python `_op_reset_action_delay`：命中当前回合持有者时，
                    // 结束本回合不重置跑道，并在其下一次自然回合跳过主动作。
                    if skip_turn && self.current_turn_entity.as_deref() == Some(tid.as_str()) {
                        self.pending_turn_reset_distance = None;
                        self.pending_turn_set_delay_dist = None;
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.skip_current_turn = true;
                            e.skip_reset_dist_on_turn_end = true;
                        }
                    }
                }
            }
            "SetActionDelayNearTarget" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let ref_tid = resolve_target_type(
                    self,
                    map.get("ReferenceTargetType").or_else(|| map.get("NearTargetType")),
                    ctx,
                )
                .into_iter()
                .next();
                let near_type = map
                    .get("NearType")
                    .and_then(Value::as_str)
                    .unwrap_or("After");
                if let Some(rtid) = ref_tid {
                    let ref_spd = self.calculate_entity_stat(&rtid, StatType::Speed, false, None);
                    let (near_dist, ref_av) = self
                        .get_entity(&rtid)
                        .map(|e| {
                            let d = e.distance_remaining;
                            let av = if ref_spd > 0.0 { d / ref_spd } else { 0.0 };
                            (d, av)
                        })
                        .unwrap_or((0.0, 0.0));
                    for tid in targets {
                        if tid.is_empty() || tid == rtid {
                            continue;
                        }
                        let skip = self.get_entity(&tid).map_or(true, |e| {
                            !e.action_state_false_keys.is_empty()
                                || (e.action_delay_locked
                                    && !e.action_delay_lock_whitelist.contains(&ctx.caster_id))
                        });
                        if skip {
                            continue;
                        }
                        let spd = self.calculate_entity_stat(&tid, StatType::Speed, false, None);
                        if near_dist <= 1e-6 {
                            let alive = if let Some(e) = self.get_entity_mut(&tid) {
                                e.distance_remaining = 0.0;
                                e.current_hp > 0.0 || e.is_infinite_hp
                            } else {
                                false
                            };
                            if alive && self.current_turn_entity.as_deref() != Some(tid.as_str()) {
                                self.ready_queue.retain(|n| n != &tid);
                                self.natural_due_names.remove(&tid);
                                if let Some(idx) = self.ready_queue.iter().position(|n| n == &rtid) {
                                    let insert_at = if near_type == "After" { idx + 1 } else { idx };
                                    self.ready_queue.insert(insert_at, tid.clone());
                                } else {
                                    self.notify_entity_ready(&tid, near_type == "Before");
                                }
                            }
                        } else {
                            let eps_av = if near_type == "After" { 1e-4 } else { -1e-4 };
                            let target_dist = if spd > 0.0 {
                                ((ref_av + eps_av) * spd).max(0.0)
                            } else {
                                (near_dist + if near_type == "After" { 1e-2 } else { -1e-2 }).max(0.0)
                            };
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.distance_remaining = target_dist;
                            }
                            if target_dist <= 1e-6 {
                                if self.current_turn_entity.as_deref() != Some(tid.as_str()) {
                                    self.notify_entity_ready(&tid, near_type == "Before");
                                }
                            } else {
                                self.ready_queue.retain(|n| n != &tid);
                                self.natural_due_names.remove(&tid);
                            }
                        }
                    }
                }
            }
            "SetupActionDelayLink" | "ForceSyncActionDelayLink" => {
                self.sync_views_fast();
                let is_force_sync = map.get("$type").and_then(Value::as_str)
                    == Some("RPG.GameCore.ForceSyncActionDelayLink");
                let is_init = map
                    .get("IsInit")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_force_sync || is_init {
                    let owner_id = resolve_target_type(self, map.get("LinkOwner"), ctx)
                        .into_iter()
                        .next();
                    let followers = resolve_target_type(self, map.get("Follower"), ctx);
                    let order = map
                        .get("OrderInLink")
                        .and_then(Value::as_i64)
                        .unwrap_or(1);
                    let after = order >= 0;
                    if let Some(rtid) = owner_id {
                        let ref_spd =
                            self.calculate_entity_stat(&rtid, StatType::Speed, false, None);
                        let (near_dist, ref_av) = self
                            .get_entity(&rtid)
                            .map(|e| {
                                let d = e.distance_remaining;
                                let av = if ref_spd > 0.0 { d / ref_spd } else { 0.0 };
                                (d, av)
                            })
                            .unwrap_or((0.0, 0.0));
                        for tid in followers {
                            if tid.is_empty() || tid == rtid {
                                continue;
                            }
                            let skip = self.get_entity(&tid).map_or(true, |e| {
                                !e.action_state_false_keys.is_empty()
                                    || (e.action_delay_locked
                                        && !e.action_delay_lock_whitelist.contains(&ctx.caster_id))
                            });
                            if skip {
                                continue;
                            }
                            let spd =
                                self.calculate_entity_stat(&tid, StatType::Speed, false, None);
                            if near_dist <= 1e-6 {
                                let alive = if let Some(e) = self.get_entity_mut(&tid) {
                                    e.distance_remaining = 0.0;
                                    e.current_hp > 0.0 || e.is_infinite_hp
                                } else {
                                    false
                                };
                                if alive
                                    && self.current_turn_entity.as_deref() != Some(tid.as_str())
                                {
                                    self.ready_queue.retain(|n| n != &tid);
                                    self.natural_due_names.remove(&tid);
                                    if let Some(idx) =
                                        self.ready_queue.iter().position(|n| n == &rtid)
                                    {
                                        let insert_at = if after { idx + 1 } else { idx };
                                        self.ready_queue.insert(insert_at, tid.clone());
                                    } else {
                                        self.notify_entity_ready(&tid, !after);
                                    }
                                }
                            } else {
                                let eps_av = if after { 1e-4 } else { -1e-4 };
                                let target_dist = if spd > 0.0 {
                                    ((ref_av + eps_av) * spd).max(0.0)
                                } else {
                                    (near_dist + if after { 1e-2 } else { -1e-2 }).max(0.0)
                                };
                                if let Some(e) = self.get_entity_mut(&tid) {
                                    e.distance_remaining = target_dist;
                                }
                                if target_dist <= 1e-6 {
                                    if self.current_turn_entity.as_deref() != Some(tid.as_str()) {
                                        self.notify_entity_ready(&tid, !after);
                                    }
                                } else {
                                    self.ready_queue.retain(|n| n != &tid);
                                    self.natural_due_names.remove(&tid);
                                }
                            }
                        }
                    }
                }
            }
            "SetControlSkillMapping" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let ctrl_key = str_val(
                    map.get("ControlSkillType")
                        .or_else(|| map.get("ControlSkillName"))
                        .or_else(|| map.get("ControlSkill"))
                        .or_else(|| map.get("SkillIndex")),
                );
                let target_skill = str_val(
                    map.get("SkillTriggerKey")
                        .or_else(|| map.get("TargetSkillName"))
                        .or_else(|| map.get("SkillName"))
                        .or_else(|| map.get("MappedSkillName")),
                );
                let is_reset = map.get("Reset").and_then(Value::as_bool).unwrap_or(false)
                    || target_skill.is_empty();
                let eff_ctrl = if ctrl_key.is_empty() {
                    "ControlSkill01".to_string()
                } else {
                    ctrl_key
                };
                for tid in targets {
                    if is_reset {
                        self.control_skill_mapping.remove(&(tid, eff_ctrl.clone()));
                    } else {
                        self.control_skill_mapping
                            .insert((tid, eff_ctrl.clone()), target_skill.clone());
                    }
                }
            }
            "ModifySP" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let val = self.eval_dynamic_value(
                    if map.contains_key("ModifyValue") {
                        map.get("ModifyValue")
                    } else {
                        map.get("Value")
                    },
                    ctx,
                    0.0,
                );
                let ignore_block = map
                    .get("IgnoreBlock")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    let ep_tid = match self.get_entity(&tid) {
                        Some(e) if e.is_memosprite && e.max_energy <= 0.0 => {
                            match e.master_name.clone() {
                                Some(mn) => mn,
                                None => continue,
                            }
                        }
                        Some(_) => tid.clone(),
                        None => continue,
                    };
                    let (uses_special, is_blocked) = self
                        .get_entity(&ep_tid)
                        .map(|e| (e.uses_special_sp, e.blocked_command_types.contains("ModifySP")))
                        .unwrap_or((false, false));
                    if !ignore_block
                        && (is_blocked
                            || (uses_special && !(mfunc == "Set" && ep_tid == ctx.caster_id)))
                    {
                        continue;
                    }
                    if let Some(e) = self.get_entity_mut(&ep_tid) {
                        let max_ep = e.max_energy;
                        match mfunc {
                            "Set" => {
                                e.energy = if max_ep > 0.0 {
                                    val.clamp(0.0, max_ep)
                                } else {
                                    val.max(0.0)
                                };
                            }
                            "Sub" | "Minus" => {
                                e.energy = (e.energy - val).max(0.0);
                            }
                            _ => {
                                e.energy = if max_ep > 0.0 {
                                    (e.energy + val).clamp(0.0, max_ep)
                                } else {
                                    (e.energy + val).max(0.0)
                                };
                            }
                        }
                    }
                }
            }
            "ModifySPNew" | "ModifySpecialSP" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let sp_base = self.active_skill_sp_base.unwrap_or(0.0);
                let is_special = t == "RPG.GameCore.ModifySpecialSP";
                let ignore_block = map
                    .get("IgnoreBlock")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || is_special;
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    let ep_tid = match self.get_entity(&tid) {
                        Some(e) if e.is_memosprite && e.max_energy <= 0.0 => {
                            match e.master_name.clone() {
                                Some(mn) => mn,
                                None => continue,
                            }
                        }
                        Some(_) => tid.clone(),
                        None => continue,
                    };
                    let (uses_special, is_blocked) = self
                        .get_entity(&ep_tid)
                        .map(|e| (e.uses_special_sp, e.blocked_command_types.contains("ModifySP")))
                        .unwrap_or((false, false));
                    if !ignore_block && (is_blocked || uses_special) {
                        continue;
                    }
                    let err = self.calculate_entity_stat(&ep_tid, StatType::Err, false, None);
                    let max_ep = self
                        .get_entity(&ep_tid)
                        .map(|e| e.max_energy)
                        .unwrap_or(0.0);
                    if let Some(sv) = map.get("SetValue") {
                        let cur_e = self.get_entity(&ep_tid).map(|e| e.energy).unwrap_or(0.0);
                        let v = self.eval_dynamic_value(Some(sv), ctx, cur_e);
                        if let Some(e) = self.get_entity_mut(&ep_tid) {
                            e.energy = if max_ep > 0.0 {
                                v.clamp(0.0, max_ep)
                            } else {
                                v.max(0.0)
                            };
                        }
                        self.check_property_changes(Some(&ep_tid))?;
                        continue;
                    }
                    if let Some(sr) = map.get("SetMaxSPRatio") {
                        let r = self.eval_dynamic_value(Some(sr), ctx, 0.0);
                        if max_ep > 0.0 {
                            if let Some(e) = self.get_entity_mut(&ep_tid) {
                                e.energy = (max_ep * r).clamp(0.0, max_ep);
                            }
                            self.check_property_changes(Some(&ep_tid))?;
                        }
                        continue;
                    }
                    let mut total_gain = 0.0;
                    if let Some(v) = map.get("AddValue") {
                        total_gain += self.eval_dynamic_value(Some(v), ctx, 0.0) * err;
                    }
                    if let Some(v) = map.get("AddMaxSPRatio") {
                        total_gain += max_ep * self.eval_dynamic_value(Some(v), ctx, 0.0) * err;
                    }
                    if let Some(v) = map.get("AddRatio") {
                        self.skill_sp_ratio_granted = true;
                        self.skill_sp_explicit_modify_granted = true;
                        total_gain += sp_base * self.eval_dynamic_value(Some(v), ctx, 0.0) * err;
                    }
                    if let Some(v) = map.get("FixedAddValue") {
                        total_gain += self.eval_dynamic_value(Some(v), ctx, 0.0);
                    }
                    if let Some(v) = map.get("FixedAddMaxSPRatio") {
                        total_gain += max_ep * self.eval_dynamic_value(Some(v), ctx, 0.0);
                    }
                    if let Some(v) = map.get("FixedAddRatio") {
                        self.skill_sp_ratio_granted = true;
                        self.skill_sp_explicit_modify_granted = true;
                        total_gain += sp_base * self.eval_dynamic_value(Some(v), ctx, 0.0);
                    }
                    if total_gain != 0.0 {
                        if let Some(e) = self.get_entity_mut(&ep_tid) {
                            e.energy = if max_ep > 0.0 {
                                (e.energy + total_gain).clamp(0.0, max_ep)
                            } else {
                                (e.energy + total_gain).max(0.0)
                            };
                        }
                        self.check_property_changes(Some(&ep_tid))?;
                    }
                }
            }
            "ModifyTeamBoostPoint" | "ModifyBP" => {
                let raw = self
                    .eval_dynamic_value(
                        map.get("ModifyValue")
                            .or_else(|| map.get("AddValue"))
                            .or_else(|| map.get("Value")),
                        ctx,
                        0.0,
                    )
                    .round_ties_even() as i32;
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let delta = match mfunc {
                    "Sub" | "Minus" => -raw,
                    _ => raw,
                };
                let actual_delta = if delta > 0 {
                    self.sp.generate(delta, &ctx.caster_id, &ctx.ability_name, self.current_av)
                } else if delta < 0 {
                    if self.consume_sp_with_boost(&ctx.caster_id, -delta, &ctx.ability_name) {
                        delta
                    } else {
                        0
                    }
                } else {
                    0
                };
                if delta != 0 {
                    let mut sp_ctx = ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                    sp_ctx.change_value = actual_delta as f64;
                    sp_ctx.change_raw_delta = delta as f64;
                    self.dispatch_event("OnSPChange", Some(&ctx.caster_id), &mut sp_ctx)?;
                    self.dispatch_listen_bp_change(&ctx.caster_id, actual_delta, delta)?;
                }
            }
            "ModifyTeamBoostPointMax" => {
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let mval = self
                    .eval_dynamic_value(map.get("ModifyValue"), ctx, 0.0)
                    .round_ties_even() as i32;
                let cur_max = self.sp.max_sp;
                let new_max = match mfunc {
                    "Set" => mval,
                    "Sub" | "Minus" => cur_max - mval,
                    _ => cur_max + mval,
                };
                self.sp.set_max_sp(new_max.max(1));
            }
            "ModifyElationPoint" => {
                let delta = self.eval_dynamic_value(
                    map.get("AddValue").or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                self.modify_elation_points(delta, false)?;
            }

            // ==================== Combat Ops ====================
            "DamageByAttackProperty" => {
                self.exec_damage_by_attack_property(map, ctx)?;
            }
            "DamagePerformFinish" => {
                self.settle_attack_boundary()?;
            }
            "SummonMonster" => {
                self.exec_summon_monster(map, ctx)?;
            }
            "InfiniteWaveAddCurWaveMaxCount" => {
                let delta = self.eval_dynamic_value(map.get("AddDelta"), ctx, 0.0).round() as i64;
                self.infinite_wave_max_count = (self.infinite_wave_max_count as i64 + delta).max(0) as usize;
            }
            "LevelChallengeTurnAcc" => {
                self.challenge_turns_elapsed += 1;
            }
            "RecordEntityFormationIndex" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                for tid in targets {
                    let mut fidx: i32 = 0;
                    for e in &self.entities {
                        if !e.is_enemy
                            || e.is_stage_controller
                            || e.is_battle_event
                            || e.is_countdown
                            || e.not_in_formation
                            || self.removed_from_formation.contains(&e.name)
                        {
                            continue;
                        }
                        if e.name == tid {
                            let slot = e
                                .infinite_formation_slot
                                .map(|s| s as i32)
                                .unwrap_or(fidx);
                            if !self.recorded_formation_slots.contains(&slot) {
                                self.recorded_formation_slots.push(slot);
                            }
                            break;
                        }
                        fidx += 1;
                    }
                }
            }
            "ClearRecordEntityFormation" => {
                self.recorded_formation_slots.clear();
                for e in &self.entities {
                    if e.is_enemy && !e.is_stage_controller && !e.is_battle_event && !e.is_countdown && e.current_hp <= 0.0 && !e.in_deathrattle_limbo {
                        self.removed_from_formation.insert(e.name.clone());
                    }
                }
            }
            "InfiniteWaveNextMonsterId" => {
                let cur = self.infinite_wave_cursor;
                let limit = self.infinite_wave_pool.len().min(self.infinite_wave_max_count);
                let (next_mid, next_eg) = if cur < limit {
                    let (ref bp, eg) = self.infinite_wave_pool[cur];
                    (bp.monster_id as f64, eg as f64)
                } else {
                    (0.0, 0.0)
                };
                let slot = self.recorded_formation_slots.pop().map(|s| s as f64).unwrap_or(-1.0);
                for (key_field, val) in [
                    ("MonsterIDKey", next_mid),
                    ("EliteGroupKey", next_eg),
                    ("MonsterSlotKey", slot),
                ] {
                    let kname = str_val(map.get(key_field));
                    if !kname.is_empty() {
                        let kh = dotnet_hash(&kname);
                        ctx.local_dynamics.insert(kh, val);
                        self.entity_dynamics.insert((ctx.caster_id.clone(), kh), val);
                    }
                }
            }
            "CreateBattleEvent" => {
                self.exec_create_battle_event(map, ctx)?;
                self.mark_views_dirty();
            }
            "ChangeBattleEventOwner" => {
                self.exec_change_battle_event_owner(map, ctx)?;
                self.mark_views_dirty();
            }
            "CreateServant" => {
                self.exec_create_servant(map, ctx)?;
                self.mark_views_dirty();
            }
            "SetCurrentTurnActionEntity" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if let Some(first) = targets.into_iter().next() {
                    self.override_turn_action_entity_id = Some(first);
                }
            }
            "AttachAvatarChange" => {
                self.exec_attach_avatar_change(map, ctx)?;
                self.mark_views_dirty();
            }
            "DetachAvatarChange" => {
                self.exec_detach_avatar_change(map, ctx)?;
                self.mark_views_dirty();
            }
            "HealHP" => {
                self.exec_heal_hp(map, ctx)?;
            }
            "SetHP" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let change_reason = str_val(map.get("ChangeReason"));
                if map.contains_key("ModifyRatio") {
                    let ratio = self.eval_dynamic_value(map.get("ModifyRatio"), ctx, -1.0);
                    if ratio >= 0.0 {
                        for tid in targets {
                            let eligible = self.get_entity(&tid).is_some_and(|e| {
                                if e.is_infinite_hp && change_reason == "DirtyHPDamage" {
                                    return false;
                                }
                                e.current_hp > 0.0
                                    || e.vm_limbo_pending
                                    || e.in_deathrattle_limbo
                                    || e.in_servant_init
                            });
                            if !eligible {
                                continue;
                            }
                            let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                            let mut delta = 0.0;
                            if let Some(e) = self.get_entity_mut(&tid) {
                                let eff_max = if max_hp > 0.0 { max_hp } else { e.base_max_hp };
                                let old_hp = e.current_hp;
                                e.current_hp = (eff_max * ratio).clamp(0.0, eff_max);
                                e.hp_explicitly_set = true;
                                if e.current_hp > 0.0 {
                                    e.vm_limbo_pending = false;
                                    e.vm_phase_change_pending = false;
                                }
                                delta = e.current_hp - old_hp;
                            }
                            if delta.abs() > 1e-6 {
                                self.sync_hp_shared_subtargets(&tid);
                                let mut hp_ctx = ExecutionContext::new(tid.clone(), "");
                                hp_ctx.param_entity_id = Some(ctx.caster_id.clone());
                                hp_ctx.change_value = delta;
                                hp_ctx.change_reason = change_reason.clone();
                                self.dispatch_event("OnHPChange", Some(&tid), &mut hp_ctx)?;
                                let mut l_ctx = ExecutionContext::new(tid.clone(), "");
                                l_ctx.param_entity_id = Some(tid.clone());
                                l_ctx.change_value = delta;
                                self.dispatch_event("OnListenHPChange", None, &mut l_ctx)?;
                            }
                        }
                    }
                } else {
                    let val = self.eval_dynamic_value(
                        map.get("ModifyValue").or_else(|| map.get("Value")),
                        ctx,
                        -1.0,
                    );
                    if val >= 0.0 {
                        for tid in targets {
                            let eligible = self.get_entity(&tid).is_some_and(|e| {
                                if e.is_infinite_hp && change_reason == "DirtyHPDamage" {
                                    return false;
                                }
                                e.current_hp > 0.0 || e.in_servant_init
                            });
                            if !eligible {
                                continue;
                            }
                            let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                            let mut delta = 0.0;
                            if let Some(e) = self.get_entity_mut(&tid) {
                                let eff_max = if max_hp > 0.0 { max_hp } else { e.base_max_hp.max(val) };
                                let old_hp = e.current_hp;
                                e.current_hp = val.clamp(0.0, eff_max);
                                e.hp_explicitly_set = true;
                                delta = e.current_hp - old_hp;
                            }
                            if delta.abs() > 1e-6 {
                                self.sync_hp_shared_subtargets(&tid);
                                let mut hp_ctx = ExecutionContext::new(tid.clone(), "");
                                hp_ctx.param_entity_id = Some(ctx.caster_id.clone());
                                hp_ctx.change_value = delta;
                                hp_ctx.change_reason = change_reason.clone();
                                self.dispatch_event("OnHPChange", Some(&tid), &mut hp_ctx)?;
                                let mut l_ctx = ExecutionContext::new(tid.clone(), "");
                                l_ctx.param_entity_id = Some(tid.clone());
                                l_ctx.change_value = delta;
                                self.dispatch_event("OnListenHPChange", None, &mut l_ctx)?;
                            }
                        }
                    }
                }
            }
            "LoseHP" | "LoseHPByRatio" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let can_kill = map.get("CanKill").and_then(Value::as_bool).unwrap_or(false);
                let consume_shield = map
                    .get("ConsumeShield")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ratio_type = map
                    .get("RatioType")
                    .and_then(Value::as_str)
                    .unwrap_or("CurrentHP");
                let has_dmg_val = map.contains_key("DamageValue") && !map.contains_key("Ratio");
                let has_ratio = map.contains_key("Ratio") || t == "RPG.GameCore.LoseHPByRatio";
                let ratio_or_val = self.eval_dynamic_value(
                    if has_dmg_val {
                        map.get("DamageValue")
                    } else {
                        map.get("Ratio")
                            .or_else(|| map.get("LoseHPValue"))
                            .or_else(|| map.get("Value"))
                    },
                    ctx,
                    0.0,
                );
                let explicit_floor = map
                    .get("Floor")
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0));
                let dyn_set = str_val(map.get("DynamicFloatSet"));
                for tid in targets {
                    let max_hp =
                        self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                    let Some((cur_hp, is_enemy, is_inf, neg_enabled)) = self
                        .get_entity(&tid)
                        .map(|e| {
                            (
                                e.current_hp,
                                e.is_enemy,
                                e.is_infinite_hp,
                                e.negative_hp_enabled,
                            )
                        })
                    else {
                        continue;
                    };
                    if is_inf || cur_hp <= 0.0 {
                        continue;
                    }
                    let raw_loss = if has_dmg_val || !has_ratio {
                        ratio_or_val
                    } else {
                        let base = if ratio_type == "CurrentHP" {
                            cur_hp
                        } else {
                            max_hp
                        };
                        base * ratio_or_val
                    };
                    if raw_loss <= 0.0 {
                        continue;
                    }
                    let _ = can_kill;
                    let eff_floor = if let Some(fl) = explicit_floor {
                        fl
                    } else if is_enemy {
                        0.0
                    } else if neg_enabled {
                        1.0
                    } else if has_ratio
                        && !has_dmg_val
                        && ratio_type == "CurrentHP"
                        && ratio_or_val >= 1.0 - 1e-6
                    {
                        0.0
                    } else {
                        1.0
                    };
                    let mut rem = raw_loss;
                    let mut actual_loss = 0.0;
                    let mut lock_hp_reached = false;
                    let mut should_fire_mortal = false;
                    let mut phase_floor = eff_floor;
                    let mut limbo_triggered = false;
                    if consume_shield && rem > 0.0 {
                        if is_enemy {
                            rem = self.intercept_single_block_damage(&tid, rem, false)?.0;
                        }
                        if rem > 0.0 {
                            rem = self.intercept_team_block_damage(&tid, rem)?;
                        }
                        if rem > 0.0 {
                            rem = self.absorb_entity_shield(&tid, rem, false)?.1;
                        }
                    }
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if e.is_enemy && !e.is_infinite_hp && rem > 0.0 && e.current_hp > 0.0 && e.current_hp - rem <= 0.0 {
                            if e.monster_phase.max(1) < e.max_phase.max(1) {
                                phase_floor = phase_floor.max(1.0);
                                e.vm_limbo_pending = true;
                                limbo_triggered = true;
                            } else if phase_floor <= 0.0 {
                                should_fire_mortal = true;
                            }
                        }
                    }
                    if should_fire_mortal {
                        let mut mortal_ctx = ExecutionContext::new(&tid, "");
                        mortal_ctx.param_entity_id = Some(ctx.caster_id.clone());
                        mortal_ctx.change_value = rem;
                        self.dispatch_event("OnBeforeMortallyWonded", Some(&tid), &mut mortal_ctx)?;
                    }
                    if let Some(e) = self.get_entity_mut(&tid) {
                        let locked_floor = e.min_locked_hp_floor();
                        let before_hp = e.current_hp;
                        if locked_floor > 0.0
                            && before_hp >= locked_floor - 1e-6
                            && before_hp - rem < locked_floor
                        {
                            lock_hp_reached = true;
                        }
                        let hp_floor = phase_floor.max(locked_floor);
                        actual_loss = (e.current_hp - hp_floor).min(rem).max(0.0);
                        if actual_loss > 0.0 {
                            e.current_hp -= actual_loss;
                        }
                    }
                    if lock_hp_reached {
                        let mut lock_ctx = ExecutionContext::new(&tid, "");
                        lock_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnLockHPThresholdReached", Some(&tid), &mut lock_ctx)?;
                    }
                    if actual_loss > 0.0 {
                        if self.diag.trace_enabled && is_enemy && actual_loss > 1000.0 {
                            self.diag.delay_diag.push((
                                self.current_av,
                                tid.clone(),
                                raw_loss,
                                actual_loss,
                                format!("lose_hp(ab={},src={},amt={actual_loss:.1})", ctx.ability_name, ctx.caster_id),
                                self.current_turn_entity.clone().unwrap_or_default(),
                                Vec::new(),
                            ));
                        }
                        if !dyn_set.is_empty() && max_hp > 0.0 {
                            self.entity_dynamics.insert(
                                (ctx.caster_id.clone(), dotnet_hash(&dyn_set)),
                                actual_loss / max_hp,
                            );
                        }
                        self.sync_hp_shared_subtargets(&tid);
                        self.emit_hp_change(&tid, -actual_loss, None, "", false)?;
                        let became_dead = is_enemy
                            && !is_inf
                            && self
                                .get_entity(&tid)
                                .is_some_and(|e| e.current_hp <= 0.0);
                        if became_dead {
                            if self.modifier_engine.has_behavior_flag(&tid, "Deathrattle", None) {
                                if let Some(te) = self.get_entity_mut(&tid) {
                                    te.in_deathrattle_limbo = true;
                                }
                            }
                            let eff_killer = if ctx.caster_id == "__LEVEL__" || ctx.caster_id == tid {
                                ctx.param_entity_id
                                    .clone()
                                    .unwrap_or_else(|| ctx.caster_id.clone())
                            } else {
                                ctx.caster_id.clone()
                            };
                            if !self.pending_dying_entities.iter().any(|(d, _)| d == &tid) {
                                self.pending_dying_entities.push((tid.clone(), eff_killer));
                            }
                        }
                    }
                    if limbo_triggered {
                        let eff_killer = if ctx.caster_id == "__LEVEL__" || ctx.caster_id == tid {
                            ctx.param_entity_id
                                .clone()
                                .unwrap_or_else(|| ctx.caster_id.clone())
                        } else {
                            ctx.caster_id.clone()
                        };
                        self.trigger_or_defer_limbo(&tid, &eff_killer)?;
                    }
                }
            }

            // ==================== TaskListTemplate Ops ====================
            "IncludeTaskListTemplate"
            | "IncludeGlobalTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
            }
            "TriggerParallelTaskListTemplate" => {
                if let Some(Value::Array(tpls)) = map.get("Templates") {
                    let first_tpl = tpls
                        .first()
                        .and_then(|v| v.as_object().and_then(|m| m.get("Name")).or(Some(v)))
                        .map(|v| str_val(Some(v)))
                        .unwrap_or_default();
                    let mut sub_ctx = self.build_template_sub_ctx(map, ctx, &first_tpl);
                    for tpl_item in tpls {
                        if let Some(tm) = tpl_item.as_object() {
                            let pcount = if tm.get("ParallelCount").is_some() {
                                self.eval_dynamic_value(tm.get("ParallelCount"), &sub_ctx, 1.0)
                                    .round_ties_even()
                                    .clamp(0.0, 64.0) as usize
                            } else {
                                1
                            };
                            for _ in 0..pcount {
                                self.exec_include_template(tm, &mut sub_ctx)?;
                            }
                        }
                    }
                }
            }
            "TaskTemplateFetchParamSequence" => {
                let pname = map.get("ParamName").and_then(Value::as_str).unwrap_or("");
                if !pname.is_empty() {
                    if let Some(seq) = ctx
                        .template_param_sequences
                        .as_ref()
                        .and_then(|m| m.get(pname))
                        .cloned()
                    {
                        self.execute_tasks(&seq, ctx)?;
                    }
                }
            }
            "ShowBattleCardBuffSelection" => {
                self.exec_show_battle_card_buff_selection(map, ctx)?;
            }
            "EOCFKGFAPHJ" => {
                self.exec_add_common_skill_pool(map, ctx);
            }
            "MOPOKJECALI" => {
                self.exec_remap_control_skill_mapping(map, ctx);
            }
            "DGAOCHGKJKJ" => {
                self.exec_reset_control_skill_mapping(map, ctx);
            }
            "AutoUseUltraSkill" => {
                self.exec_auto_use_ultra_skill(map, ctx);
            }

            // ==================== Extended Dynamic Value Ops ====================
            "SetDynamicValueByVariateType" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let vtype = map.get("VariateType").and_then(Value::as_str).unwrap_or("");
                let owner_or_caster = || {
                    ctx.modifier_owner_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&ctx.caster_id)
                        .to_string()
                };
                let read_tid = if map.contains_key("ReadTargetType") {
                    resolve_target_type(self, map.get("ReadTargetType"), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(owner_or_caster)
                } else if vtype == "TargetCharacterID" && map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(owner_or_caster)
                } else {
                    owner_or_caster()
                };
                let val = match vtype {
                    "ParamValue" => ctx.change_value,
                    "ParamValue2" => ctx.change_value2,
                    "MaxMonsterPhase" => self
                        .get_entity(&read_tid)
                        .map(|e| e.max_phase.max(1) as f64)
                        .unwrap_or(1.0),
                    "TargetCharacterID" => self
                        .get_entity(&read_tid)
                        .map(|e| {
                            if e.is_enemy && e.monster_id > 0 {
                                e.monster_id as f64
                            } else {
                                e.avatar_id as f64
                            }
                        })
                        .unwrap_or(0.0),
                    _ => 0.0,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByDamageDataProperty" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = map
                    .get("Property")
                    .and_then(Value::as_str)
                    .unwrap_or("FinalDamage");
                let val = ctx
                    .damage_data
                    .as_ref()
                    .and_then(|d| d.get(prop))
                    .copied()
                    .unwrap_or(0.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByHealDataProperty" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = map
                    .get("Property")
                    .and_then(Value::as_str)
                    .unwrap_or("HealValue");
                let val = ctx
                    .heal_data
                    .as_ref()
                    .and_then(|d| d.get(prop))
                    .copied()
                    .unwrap_or(0.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByCharacterCount" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let mut targets = resolve_target_type(
                    self,
                    map.get("ReadTargetType").or_else(|| map.get("TargetType")),
                    ctx,
                );
                if map.get("AliveOnly").and_then(Value::as_bool).unwrap_or(false) {
                    targets.retain(|tid| {
                        self.get_entity(tid).is_some_and(|e| {
                            !e.in_deathrattle_limbo
                                && !(e.vm_limbo_pending
                                    && self
                                        .modifier_engine
                                        .has_behavior_flag(tid, "Deathrattle", None))
                                && (e.current_hp > 0.0 || e.is_infinite_hp)
                        })
                    });
                }
                if let Some(pred) = map.get("Predicate") {
                    let mut kept = Vec::new();
                    for tid in targets {
                        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                        ctx.param_entity_stack.push(prev_p1.clone());
                        let r = eval_predicate(self, Some(pred), ctx);
                        ctx.param_entity_stack.pop();
                        ctx.param_entity_id = prev_p1;
                        if r? {
                            kept.push(tid);
                        }
                    }
                    targets = kept;
                }
                self.write_dynamic_scoped(map, ctx, kh, targets.len() as f64)?;
            }
            "SetDynamicValueByCopying" => {
                self.sync_views_fast();
                let from_kh = map
                    .get("FromDynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let to_kh = map
                    .get("ToDynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let from_tid = resolve_target_type(self, map.get("FromTargetType"), ctx)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| ctx.caster_id.clone());
                let from_mod = str_val(map.get("FromModifierName"));
                let mod_val = if !from_mod.is_empty() {
                    let uids = self
                        .modifier_engine
                        .get_owner_modifier_uids(&from_tid, Some(&from_mod));
                    uids.first().and_then(|&u| {
                        self.modifier_engine
                            .get_modifier(u)
                            .and_then(|m| m.dynamic_values.get(&from_kh).copied())
                    })
                } else {
                    None
                };
                let val = mod_val.unwrap_or_else(|| self.get_dynamic_value(&from_tid, from_kh, ctx));
                let scope = map
                    .get("TargetContextScope")
                    .or_else(|| map.get("ContextScope"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if scope == "ContextTaskTemplate"
                    || (scope.is_empty()
                        && ctx
                            .template_dynamics
                            .as_ref()
                            .is_some_and(|td| td.contains_key(&to_kh)))
                {
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(to_kh, val);
                    }
                    ctx.local_dynamics.insert(to_kh, val);
                } else if scope == "ContextAbility" {
                    ctx.local_dynamics.insert(to_kh, val);
                } else {
                    let to_targets = if map.contains_key("ToTargetType") {
                        resolve_target_type(self, map.get("ToTargetType"), ctx)
                    } else {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    };
                    let mut mod_target: Option<u64> = None;
                    if let Some(uid) = ctx.modifier_uid {
                        if scope == "ContextModifier" || scope == "Modifier" {
                            mod_target = Some(uid);
                        } else if !matches!(scope, "ContextCaster" | "SummonerEntity" | "TargetEntity") {
                            let belongs_to_mod = self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                                let owner_ok = !map.contains_key("ToTargetType")
                                    || to_targets.first().is_some_and(|t| t == &m.owner_id);
                                if !owner_ok {
                                    return false;
                                }
                                m.dynamic_values.contains_key(&to_kh)
                                    || self
                                        .bundle
                                        .lookup_modifier_with_ref(
                                            &m.name,
                                            &m.reference_mod_name,
                                            &m.ability_name,
                                        )
                                        .is_some_and(|def| def.dynamic_float_keys.contains(&to_kh))
                            });
                            if belongs_to_mod {
                                mod_target = Some(uid);
                            }
                        }
                    }
                    if let Some(uid) = mod_target {
                        let old_val = self.read_modifier_dynamic(uid, to_kh);
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.dynamic_values.insert(to_kh, val);
                        }
                        self.check_dynamic_value_changes(None, Some(uid), to_kh, old_val, val)?;
                    } else {
                        for tid in to_targets {
                            self.set_entity_dynamic_and_notify(&tid, to_kh, val)?;
                        }
                    }
                }
            }
            "SetDynamicValueByAttackTargetCount" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let cnt = if !ctx.attack_target_ids.is_empty() {
                    ctx.attack_target_ids.len()
                } else {
                    ctx.ability_target_ids.len()
                };
                self.write_dynamic_scoped(map, ctx, kh, cnt as f64)?;
            }
            "SetDynamicValueByChangeValue" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let vtype = map.get("ValueType").and_then(Value::as_str).unwrap_or("");
                let val = match vtype {
                    "ClampedAdd" => ctx.change_clamped_add,
                    "RawDelta" => ctx.change_raw_delta,
                    _ => ctx.change_value,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }

            // ==================== Status / HP Lock / Lifecycle Ops ====================
            "DispelStatus" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let limit = self
                    .eval_dynamic_value(map.get("Numbers"), ctx, 99.0)
                    .round_ties_even()
                    .max(0.0) as usize;
                let req_flags: FxHashSet<String> = map
                    .get("BehaviorFlags")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let last_added = map
                    .get("Order")
                    .and_then(Value::as_str)
                    .unwrap_or("LastAdded")
                    == "LastAdded";
                for tid in targets {
                    let uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                    let mut cands: Vec<(bool, u64)> = Vec::new();
                    for uid in uids {
                        let Some(m) = self.modifier_engine.get_modifier(uid) else {
                            continue;
                        };
                        let def_opt = self.bundle.lookup_modifier_with_ref(
                            &m.name,
                            &m.reference_mod_name,
                            &m.ability_name,
                        );
                        let dispellable = self.bundle.can_dispel_modifier_for_name(
                            &m.name,
                            def_opt,
                            &m.behavior_flags,
                        );
                        if m.halo_parent_uid.is_some() || !dispellable {
                            continue;
                        }
                        let matched = if !req_flags.is_empty() {
                            m.behavior_flags.iter().any(|f| req_flags.contains(f))
                        } else {
                            m.status_type == "Debuff"
                                || m.behavior_flags.contains("STAT_CTRL")
                                || m.behavior_flags.contains("DisableAction")
                                || m.properties
                                    .get("AllDamageTypeTakenRatio")
                                    .copied()
                                    .unwrap_or(0.0)
                                    > 0.0
                        };
                        if matched {
                            let hi = m.behavior_flags.contains("DispelPriorityHigh");
                            cands.push((hi, uid));
                        }
                    }
                    if last_added {
                        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                    } else {
                        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    }
                    for (_, uid) in cands.into_iter().take(limit) {
                        self.destroy_modifier_with_lifecycle(uid)?;
                    }
                }
            }
            "LockTargetHP" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let lkey = map
                    .get("LockKey")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
                    .to_string();
                let thresh = self
                    .eval_dynamic_value(map.get("Threshold"), ctx, 1.0)
                    .max(1.0);
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.locked_hp_thresholds.insert(lkey.clone(), thresh);
                    }
                }
            }
            "LockHP" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let ratio = self
                    .eval_dynamic_value(map.get("Threshold"), ctx, 0.0)
                    .clamp(0.0, 1.0);
                let lkey = if let Some(uid) = ctx.modifier_uid {
                    format!("__lock_hp_mod_{}", uid)
                } else {
                    "__lock_hp_stage__".to_string()
                };
                for tid in targets {
                    if ratio > 0.0 {
                        let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                        let floor = if max_hp > 0.0 {
                            (max_hp * ratio).max(1.0)
                        } else {
                            1.0
                        };
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.locked_hp_thresholds.insert(lkey.clone(), floor);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.locked_hp_thresholds.remove(&lkey);
                    }
                }
            }
            "UnlockTargetHP" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let lkey = map
                    .get("LockKey")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.locked_hp_thresholds.remove(lkey);
                    }
                }
            }
            "EnableNegativeHP" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.negative_hp_enabled = true;
                    }
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.enabled_negative_hp = true;
                            m.enabled_negative_hp_targets.insert(tid);
                        }
                    }
                }
            }
            "FBCGHKLKHJN" => {
                if map.get("MEPFOEEGBEA").and_then(Value::as_str) == Some("Disable") {
                    self.sync_views_fast();
                    let target_spec = map.get("HILNFHCPEAD").or_else(|| map.get("TargetType"));
                    let mut targets = resolve_target_type(self, target_spec, ctx);
                    if targets.is_empty() {
                        targets.push(
                            ctx.modifier_owner_id
                                .clone()
                                .unwrap_or_else(|| ctx.caster_id.clone()),
                        );
                    }
                    for tid in targets {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.locked_hp_thresholds.clear();
                        }
                    }
                }
            }
            "ReinitProperty" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let prop = map.get("Property").and_then(Value::as_str).unwrap_or("");
                let val = self.eval_dynamic_value(map.get("InitValue"), ctx, 0.0);
                let has_min = map.contains_key("MinValue");
                let has_max = map.contains_key("MaxValue");
                let min_v = if has_min {
                    Some(self.eval_dynamic_value(map.get("MinValue"), ctx, 0.0))
                } else {
                    None
                };
                let max_v = if has_max {
                    Some(self.eval_dynamic_value(map.get("MaxValue"), ctx, 0.0))
                } else {
                    None
                };
                for tid in targets {
                    if !prop.is_empty() && (has_min || has_max) {
                        let is_zero = min_v.is_some_and(|v| v.abs() < 1e-12)
                            && max_v.is_some_and(|v| v.abs() < 1e-12);
                        self.modifier_engine
                            .set_reinit_zero_prop(&tid, prop, is_zero);
                    }
                    if prop == "BaseHP" && val > 0.0 {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.base_max_hp = val;
                            e.base_white_hp = val;
                            if e.current_hp > val {
                                e.current_hp = val;
                            }
                        }
                        self.sync_views_fast();
                    } else if prop == "ElationEchoPoint" && has_max {
                        let mv = max_v.unwrap_or(0.0).max(0.0);
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.elation_echo_point_max = Some(mv);
                        }
                    }
                }
                if !prop.is_empty() && (has_min || has_max) {
                    self.sync_views_fast();
                }
            }
            "SetDieImmediately" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .as_deref()
                        .unwrap_or(&ctx.caster_id)
                        .to_string()]
                };
                let enable = map.get("Enable").and_then(Value::as_bool).unwrap_or(true);
                let force_dead = map
                    .get("MakeDyingEntityDeadImmediately")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if enable {
                    for tid in targets {
                        let (in_limbo, pending_dr) = self
                            .get_entity(&tid)
                            .map(|e| (e.in_deathrattle_limbo, e.pending_deathrattle_actions))
                            .unwrap_or((false, 0));
                        if in_limbo {
                            let is_active_dr = self.active_deathrattle_entities.contains(&tid);
                            if !force_dead && (is_active_dr || pending_dr > 0) {
                                if let Some(e) = self.get_entity_mut(&tid) {
                                    e.die_immediately_after_deathrattle = true;
                                }
                            } else {
                                let mut obd_ctx = ExecutionContext::new(&tid, "");
                                obd_ctx.param_entity_id = Some(ctx.caster_id.clone());
                                self.dispatch_event("OnBeforeDying", Some(&tid), &mut obd_ctx)?;
                                self.finalize_limbo_entity(&tid)?;
                            }
                        }
                    }
                }
            }
            "ForceKill" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let mute_death = map
                    .get("MuteAllTriggerDeath")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mute_hp_change = map
                    .get("MuteHpChange")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                for tid in targets {
                    let Some((
                        is_enemy,
                        is_memosprite,
                        is_battle_event,
                        is_countdown,
                        master_name,
                        prev_hp,
                        in_limbo_now,
                        pending_dr_now,
                    )) = self.get_entity(&tid).map(|e| {
                        (
                            e.is_enemy,
                            e.is_memosprite,
                            e.is_battle_event,
                            e.is_countdown,
                            e.master_name.clone(),
                            e.current_hp,
                            e.in_deathrattle_limbo,
                            e.pending_deathrattle_actions,
                        )
                    })
                    else {
                        continue;
                    };
                    if is_enemy
                        && in_limbo_now
                        && pending_dr_now > 0
                        && self.modifier_engine.has_behavior_flag(&tid, "Deathrattle", None)
                    {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.die_immediately_after_deathrattle = true;
                        }
                        continue;
                    }
                    if is_memosprite {
                        let mut dr_ctx = ExecutionContext::new(&tid, "");
                        dr_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnDeathrattle", Some(&tid), &mut dr_ctx)?;
                        if let Some(mname) = master_name.as_deref() {
                            let mut tdr_ctx = ExecutionContext::new(mname, "");
                            tdr_ctx.param_entity_id = Some(tid.clone());
                            self.dispatch_event("OnTriggerDeathrattle", Some(mname), &mut tdr_ctx)?;
                        }
                        if !mute_death {
                            let mut has_enemy_td =
                                self.has_enemy_cast_trigger_death_modifier(&tid);
                            if !has_enemy_td {
                                if let Some(mname) = master_name.as_deref() {
                                    has_enemy_td =
                                        self.has_enemy_cast_trigger_death_modifier(mname);
                                }
                            }
                            if has_enemy_td {
                                let mut td_ctx = ExecutionContext::new(&tid, "");
                                td_ctx.param_entity_id = Some(tid.clone());
                                self.dispatch_event("OnTriggerDeath", Some(&tid), &mut td_ctx)?;
                            }
                        }
                    }
                    if !mute_death && (prev_hp > 0.0 || is_memosprite) {
                        let mut obd_ctx = ExecutionContext::new(&tid, "");
                        obd_ctx.param_entity_id = Some(ctx.caster_id.clone());
                        self.dispatch_event("OnBeforeDying", Some(&tid), &mut obd_ctx)?;
                    }
                    let (was_limbo, was_deferred_die, deferred_killer) = if let Some(e) = self.get_entity_mut(&tid) {
                        let wl = e.in_deathrattle_limbo;
                        let wd = e.deferred_listen_die;
                        let dk = std::mem::take(&mut e.deferred_listen_die_killer);
                        e.current_hp = 0.0;
                        e.in_deathrattle_limbo = false;
                        e.deferred_listen_die = false;
                        e.die_immediately_after_deathrattle = false;
                        e.pending_deathrattle_actions = 0;
                        e.locked_hp_thresholds.clear();
                        (wl, wd, dk)
                    } else {
                        (false, false, String::new())
                    };
                    if !mute_hp_change && !is_enemy && prev_hp > 0.0 {
                        self.emit_hp_change(&tid, -prev_hp, None, "ForceKill", false)?;
                    }
                    self.ready_queue.retain(|n| n != &tid);
                    self.natural_due_names.remove(&tid);
                    if is_battle_event || is_countdown {
                        if let Some(be_list) = self.named_targets_map.get_mut("BattleEventEntityList") {
                            be_list.retain(|n| n != &tid);
                        }
                    }
                    if is_enemy && !mute_death && (prev_hp > 0.0 || was_deferred_die || was_limbo) {
                        let eff_killer = if !deferred_killer.is_empty() {
                            deferred_killer
                        } else {
                            ctx.caster_id.clone()
                        };
                        self.dispatch_listen_die_once(&tid, &eff_killer)?;
                    }
                    if is_enemy {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.removed_from_battle = true;
                        }
                    }
                    self.destroy_all_modifiers_with_lifecycle(&tid)?;
                    if is_battle_event || is_countdown || is_memosprite {
                        if self.current_turn_entity.as_deref() == Some(tid.as_str()) {
                            self.current_turn_entity = None;
                        }
                    }
                    if !is_enemy && !mute_death && (prev_hp > 0.0 || is_memosprite) {
                        let mut die_ctx = ExecutionContext::new(&tid, "");
                        die_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnListenCharacterDie", None, &mut die_ctx)?;
                    }
                    if is_battle_event || is_countdown {
                        self.entities.retain(|e| e.name != tid);
                        self.mark_entities_dirty();
                    }
                }
            }
            "UseSkillOneMore" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else if !ctx.caster_id.is_empty() {
                    vec![ctx.caster_id.clone()]
                } else {
                    Vec::new()
                };
                let ctrl_type = map
                    .get("SkillType")
                    .and_then(Value::as_str)
                    .unwrap_or("ControlSkill01")
                    .to_string();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if self.attack_scope_depth > 0
                        && self
                            .pending_after_attack
                            .as_ref()
                            .is_some_and(|p| p.attacker_id == tid)
                    {
                        self.merged_attack_scope_active = true;
                    }
                    self.pending_use_skill_one_more
                        .entry(tid)
                        .or_default()
                        .push(ctrl_type.clone());
                    if !self.scheduler.continuous_action_hold() {
                        self.scheduler.acquire_continuous_action_hold();
                    }
                }
            }
            "KJNHIELIFEK" => {
                let is_close = map
                    .get("FLONKDDGCFC")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !is_close {
                    self.merged_attack_scope_active = true;
                } else {
                    let actor_id = if !ctx.caster_id.is_empty() {
                        ctx.caster_id.as_str()
                    } else {
                        ctx.modifier_owner_id.as_deref().unwrap_or("")
                    };
                    let has_pending = !actor_id.is_empty()
                        && self
                            .pending_use_skill_one_more
                            .get(actor_id)
                            .is_some_and(|q| !q.is_empty());
                    if !has_pending {
                        self.merged_attack_scope_active = false;
                    }
                }
            }
            "LockActionDelayChange" => {
                self.sync_views_fast();
                let targets = if let Some(ts) = map.get("LockTargetType").or_else(|| map.get("TargetType")) {
                    resolve_target_type(self, Some(ts), ctx)
                } else if let Some(ref oid) = ctx.modifier_owner_id {
                    vec![oid.clone()]
                } else {
                    Vec::new()
                };
                let is_lock = map.get("IsLock").and_then(Value::as_bool).unwrap_or(true);
                let wl_ids: FxHashSet<String> = map
                    .get("WhitelistSourceEntity")
                    .map(|ws| resolve_target_type(self, Some(ws), ctx).into_iter().collect())
                    .unwrap_or_default();
                for tid in targets {
                    if is_lock {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.action_delay_locked = true;
                            e.action_delay_lock_whitelist = wl_ids.clone();
                        }
                        if let Some(muid) = ctx.modifier_uid {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.applied_lock_action_delay = true;
                            }
                        }
                    } else {
                        let other_lock = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .any(|uid| {
                                ctx.modifier_uid != Some(uid)
                                    && self
                                        .modifier_engine
                                        .get_modifier(uid)
                                        .is_some_and(|m| !m.destroyed && m.applied_lock_action_delay)
                            });
                        if !other_lock {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.action_delay_locked = false;
                                e.action_delay_lock_whitelist.clear();
                            }
                        }
                    }
                }
            }
            "SetDynamicValueByWeaknessCount" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let wf = map
                    .get("WeaknessFilter")
                    .and_then(Value::as_str)
                    .unwrap_or("All");
                let src_targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let count: usize = src_targets
                    .first()
                    .and_then(|tid| self.get_entity(tid))
                    .map(|e| match wf {
                        "Original" => e.base_weaknesses.as_ref().map_or(e.weaknesses.len(), Vec::len),
                        "Added" => {
                            let Some(bw) = e.base_weaknesses.as_ref() else {
                                return 0;
                            };
                            e.weaknesses.iter().filter(|w| !bw.contains(w)).count()
                        }
                        _ => e.weaknesses.len(),
                    })
                    .unwrap_or(0);
                if map.contains_key("WriteTargetType") {
                    let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
                    if scope == "ContextTaskTemplate" || scope == "ContextAbility" {
                        self.write_dynamic_scoped(map, ctx, kh, count as f64)?;
                    } else {
                        let wtargets = resolve_target_type(self, map.get("WriteTargetType"), ctx);
                        for wt in wtargets {
                            self.write_dynamic_to_target(map, ctx, &wt, kh, count as f64)?;
                        }
                    }
                } else {
                    self.write_dynamic_scoped(map, ctx, kh, count as f64)?;
                }
            }
            "LockTargetActionDelay" => {
                self.sync_views_fast();
                let lock = map.get("Lock").and_then(Value::as_bool).unwrap_or(true);
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.action_delay_locked = lock;
                        if !lock {
                            e.action_delay_lock_whitelist.clear();
                        }
                    }
                }
            }
            "TriggerBreak" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let atk_id = ctx.caster_id.clone();
                let atk_elem = self
                    .get_entity(&atk_id)
                    .map(|e| e.element.clone())
                    .filter(|s| !s.is_empty());
                for tid in targets {
                    let Some((alive, is_broken, max_t, cur_t, first_weak)) = self
                        .get_entity(&tid)
                        .map(|e| {
                            (
                                e.current_hp > 0.0 || e.is_infinite_hp,
                                e.is_broken,
                                e.max_toughness,
                                e.current_toughness,
                                e.weaknesses.first().cloned(),
                            )
                        })
                    else {
                        continue;
                    };
                    if !alive || is_broken || max_t <= 0.0 || cur_t <= 0.0 {
                        continue;
                    }
                    let el = first_weak
                        .or_else(|| atk_elem.clone())
                        .unwrap_or_else(|| "Fire".to_string());
                    self.apply_toughness_reduction(
                        &atk_id,
                        &tid,
                        &el,
                        cur_t,
                        &ctx.ability_name,
                        None,
                    )?;
                }
            }
            "SetDynamicValueByStatusCount" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let read_targets = resolve_target_type(
                    self,
                    map.get("ReadTargetType").or_else(|| map.get("TargetType")),
                    ctx,
                );
                let want_st = map
                    .get("StatusType")
                    .and_then(Value::as_str)
                    .unwrap_or("Debuff");
                let caster_filter: Option<FxHashSet<String>> = map
                    .get("CasterFilter")
                    .map(|cf| resolve_target_type(self, Some(cf), ctx).into_iter().collect());
                let mut cnt = 0.0;
                if let Some(tid) = read_targets.first() {
                    for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                        if let Some(m) = self.modifier_engine.get_modifier(uid) {
                            if !m.destroyed
                                && m.status_type == want_st
                                && caster_filter
                                    .as_ref()
                                    .is_none_or(|cf| cf.contains(&m.caster_id))
                            {
                                cnt += 1.0;
                            }
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "SetDynamicValueByBehaviorFlagCount" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let read_targets = resolve_target_type(
                    self,
                    map.get("ReadTargetType").or_else(|| map.get("TargetType")),
                    ctx,
                );
                let flag = map
                    .get("BehaviorFlag")
                    .or_else(|| map.get("Flag"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut cnt = 0.0;
                if !flag.is_empty() {
                    if let Some(tid) = read_targets.first() {
                        for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                                if !m.destroyed && m.behavior_flags.contains(flag) {
                                    cnt += 1.0;
                                }
                            }
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "AddRegardAsAttackType" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fallback.is_empty() {
                        targets.push(fallback);
                    }
                }
                let orig_t = map
                    .get("OriginalAttackType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let regard_t = map
                    .get("RegardAttackType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uname = map.get("UniqueName").and_then(Value::as_str).unwrap_or("");
                if !orig_t.is_empty() && !regard_t.is_empty() {
                    for tid in targets {
                        if !tid.is_empty() {
                            self.regard_as_attack_types.insert(
                                (tid, orig_t.to_string(), uname.to_string()),
                                regard_t.to_string(),
                            );
                        }
                    }
                }
            }
            "ClearRegardAsAttackType" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fallback.is_empty() {
                        targets.push(fallback);
                    }
                }
                let orig_t = map
                    .get("OriginalAttackType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uname = map.get("UniqueName").and_then(Value::as_str).unwrap_or("");
                for tid in targets {
                    self.regard_as_attack_types.retain(|k, _| {
                        !(k.0 == tid
                            && (orig_t.is_empty() || k.1 == orig_t)
                            && (uname.is_empty() || k.2 == uname))
                    });
                }
            }
            "AddBehaviorFlagForModifier"
            | "RemoveBehaviorFlagForModifier" => {
                self.sync_views_fast();
                let is_add = t == "RPG.GameCore.AddBehaviorFlagForModifier";
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let mname = str_val(map.get("ModifierName"));
                let raw_key = if is_add {
                    "AddBehaviorFlags"
                } else {
                    "RemoveBehaviorFlags"
                };
                let flags: Vec<String> = map
                    .get(raw_key)
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if !flags.is_empty() {
                    let caster_filter: Option<FxHashSet<String>> = map
                        .get("CasterFilter")
                        .map(|cf| resolve_target_type(self, Some(cf), ctx).into_iter().collect());
                    for tid in targets {
                        let uids = self.modifier_engine.get_owner_modifier_uids(
                            &tid,
                            if mname.is_empty() { None } else { Some(mname.as_str()) },
                        );
                        for uid in uids {
                            let mut tb_delta: isize = 0;
                            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                                if caster_filter
                                    .as_ref()
                                    .is_some_and(|cf| !cf.contains(&m.caster_id))
                                {
                                    continue;
                                }
                                for fl in &flags {
                                    if is_add {
                                        if m.behavior_flags.insert(fl.clone()) && fl == "TeamBlock" {
                                            tb_delta += 1;
                                        }
                                    } else if m.behavior_flags.remove(fl) && fl == "TeamBlock" {
                                        tb_delta -= 1;
                                    }
                                }
                            }
                            if tb_delta > 0 {
                                self.modifier_engine.record_team_block_uid(uid);
                            } else if tb_delta < 0 {
                                self.modifier_engine.remove_team_block_uid(uid);
                            }
                        }
                    }
                }
            }

            "SetResilience"
            | "BCOAEFIKBAO"
            | "PEMEHFIAHKI"
            | "WaitParallelTimeStamp"
            | "SetTargetUniqueName"
            | "ReleaseTargetUniqueName"
            | "OwnerEntityAddAbility"
            | "AddStageAbilityByName"
            | "StackWeakness"
            | "ClearWeakness"
            | "StackWeakResistance"
            | "AddWeakByTeamAttackType"
            | "StackStatusResistance"
            | "RemoveShield"
            | "StackShield"
            | "InitShield"
            | "ModifyShield"
            | "ModifyShieldMax"
            | "DamageStance"
            | "ReduceStanceRatio" => {
                self.execute_batch3_task(t, map, ctx)?;
            }

            "SetDynamicValueByRandom"
            | "SetEntityRelationGroup"
            | "RemoveEntityFromRelationGroup"
            | "TriggerModifierCustomEvent"
            | "StackRedStance"
            | "LMJFLOFPDLL"
            | "TriggerCustomString"
            | "GlobalModifyInsertAbilityPriority"
            | "ModifyEntityBoostPoint"
            | "RemoveModifierByBehaviorFlag"
            | "AttachSkillTypeDisable"
            | "HCKGHEOLECJ"
            | "StackCrazyAIBehavior"
            | "DFDELJOIGBJ"
            | "NKLOMENKLHK"
            | "RandomSelectInTargetList"
            | "ModifySkillPropertyByName"
            | "AddBattleExtraPropertyAddition" => {
                self.execute_batch4_task(t, map, ctx)?;
            }

            "TurnInsertAbility" | "TurnInsertAction" => {
                self.sync_views_fast();
                let ab_name = str_val(map.get("AbilityName"));
                let mut prio = map
                    .get("InsertAbilityPriority")
                    .or_else(|| map.get("InsertActionPriority"))
                    .and_then(Value::as_str)
                    .unwrap_or("Character_ChainSkill")
                    .to_string();
                if let Some(Value::Object(cp)) = map.get("InsertConditionPriority") {
                    if let Some(ov) = cp.get("OverridePriority").and_then(Value::as_str) {
                        if !ov.is_empty() {
                            let ok = cp
                                .get("Predicate")
                                .map(|p| eval_predicate(self, Some(p), ctx).unwrap_or(false))
                                .unwrap_or(true);
                            if ok {
                                prio = ov.to_string();
                            }
                        }
                    }
                }
                let actors = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else if ctx.modifier_owner_id.is_some()
                    && (prio.starts_with("Monster")
                        || map
                            .get("OwnerAliveState")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.contains("Limbo"))
                        || self
                            .get_entity(&ctx.caster_id)
                            .is_none_or(|e| e.current_hp <= 0.0 && !e.is_infinite_hp))
                {
                    vec![ctx.modifier_owner_id.clone().unwrap()]
                } else {
                    vec![ctx.caster_id.clone()]
                };
                let targets = if map.contains_key("AbilityTarget") {
                    resolve_target_type(self, map.get("AbilityTarget"), ctx)
                } else if map.contains_key("AutoCastTargetType") {
                    resolve_target_type(self, map.get("AutoCastTargetType"), ctx)
                } else {
                    Vec::new()
                };
                let mut dvals = FxHashMap::default();
                if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
                    for (dk, dv) in dmap {
                        dvals.insert(dotnet_hash(dk), self.eval_dynamic_value(Some(dv), ctx, 0.0));
                    }
                }
                let mut dstrs = FxHashMap::default();
                if let Some(Value::Object(smap)) = map.get("DynamicStrings") {
                    for (sk, sv) in smap {
                        let resolved = match sv {
                            Value::Object(vm) => {
                                if vm.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                                    let ck = vm.get("Key").and_then(Value::as_str).unwrap_or("");
                                    ctx.custom_strings.get(ck).cloned().unwrap_or_default()
                                } else {
                                    let raw_s = vm
                                        .get("Value")
                                        .or_else(|| vm.get("RawString"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    ctx.custom_strings
                                        .get(raw_s)
                                        .cloned()
                                        .unwrap_or_else(|| raw_s.to_string())
                                }
                            }
                            Value::String(s) => s.clone(),
                            _ => str_val(Some(sv)),
                        };
                        dstrs.insert(sk.clone(), resolved);
                    }
                }
                let abort_behavior_flags: Vec<String> = map
                    .get("AbortBehaviorFlags")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let pre_check_limit: Option<usize> = map.get("PreCheck").and_then(|pc| {
                    let obj = pc.as_object()?;
                    let pc_type = obj.get("Type").and_then(Value::as_str).unwrap_or("");
                    let pc_dollar = obj.get("$type").and_then(Value::as_str).unwrap_or("");
                    if matches!(
                        pc_type,
                        "AbilityOwnerInsertUnusedCount" | "AbilityOwnerInsertCount"
                    ) || matches!(
                        pc_dollar,
                        "AbilityOwnerInsertUnusedCount" | "IKDAKCBKFAB"
                    ) {
                        let cnt_spec = obj.get("HOCMHABKLGJ").or_else(|| obj.get("Count"));
                        let cnt = self
                            .eval_dynamic_value(cnt_spec, ctx, 1.0)
                            .round()
                            .max(0.0) as usize;
                        Some(cnt)
                    } else {
                        None
                    }
                });
                let owner_alive_state = map
                    .get("OwnerAliveState")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let allow_limbo = owner_alive_state.contains("Limbo")
                    || owner_alive_state == "Anyone";
                let can_run_unselectable = map
                    .get("CanRunOnUnselectableTarget")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let active_predicate = map.get("ActivePredicate").cloned();
                if !ab_name.is_empty() {
                    if self.diag.trace_enabled && (actors.is_empty() || ab_name.contains("Summon")) {
                        self.diag.delay_diag.push((
                            self.current_av,
                            ctx.caster_id.clone(),
                            0.0,
                            0.0,
                            format!("insert_ab({ab_name})"),
                            self.current_turn_entity.clone().unwrap_or_default(),
                            actors.clone(),
                        ));
                    }
                    for actor_id in actors {
                        let is_level_caster = actor_id == "__LEVEL__";
                        if !is_level_caster
                            && self
                                .get_entity(&actor_id)
                                .is_some_and(|e| e.avatar_change_target_id.is_some() && !e.is_enemy)
                        {
                            continue;
                        }
                        let is_enemy_caster = !is_level_caster
                            && self.get_entity(&actor_id).is_some_and(|e| e.is_enemy);
                        if !is_level_caster
                            && !is_enemy_caster
                            && !can_run_unselectable
                            && !self.entities.iter().any(|e| {
                                e.is_enemy
                                    && !e.is_countdown
                                    && !e.is_unselectable
                                    && !e.removed_from_battle
                                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                            })
                        {
                            if let Some(Value::Array(on_abort)) = map.get("OnInsertAbort") {
                                let mut ab_ctx = ctx.clone();
                                ab_ctx.caster_id = actor_id.clone();
                                self.execute_tasks(on_abort, &mut ab_ctx)?;
                            } else if self
                                .bundle
                                .abilities
                                .get(&ab_name)
                                .is_some_and(|ab| !ab.on_insert_abort.is_empty())
                            {
                                let mut ab_ev_ctx = ExecutionContext::new(actor_id.clone(), ab_name.clone());
                                ab_ev_ctx.param_strings.push(ab_name.clone());
                                self.dispatch_event("OnInsertAbilityAbort", Some(&actor_id), &mut ab_ev_ctx)?;
                                let mut ab_ctx = ctx.clone();
                                ab_ctx.caster_id = actor_id.clone();
                                ab_ctx.ability_name = ab_name.clone();
                                self.execute_ability(&ab_name, ab_ctx, "OnInsertAbort")?;
                            }
                            continue;
                        }
                        if let Some(limit) = pre_check_limit {
                            let cur = self.count_pending_actions(&actor_id, &ab_name);
                            if cur >= limit {
                                continue;
                            }
                        }
                        let is_limbo_insert = prio == "MonsterDeathRattle"
                            || prio == "MonsterForceKill"
                            || (self.get_entity(&actor_id).is_some_and(|e| e.in_deathrattle_limbo)
                                && (prio.starts_with("MonsterBuffOthers")
                                    || owner_alive_state.contains("Limbo")));
                        if is_limbo_insert {
                            if let Some(e) = self.get_entity_mut(&actor_id) {
                                e.pending_deathrattle_actions += 1;
                            }
                        }
                        if prio == "MonsterDeathRattleTogether"
                            || prio == "DuringElationTime_MonsterDeathRattleTogether"
                        {
                            self.pending_deathrattle_together += 1;
                        }
                        if prio == "MonsterChangePhase" && self.include_phase_limbo {
                            if let Some(e) = self.get_entity_mut(&actor_id) {
                                e.vm_limbo_pending = true;
                                e.vm_phase_change_pending = true;
                            }
                        }
                        let mut pctx = ctx.clone();
                        pctx.param_entity_id = Some(actor_id.clone());
                        self.enqueue_insert_ability(PendingInsertAbility {
                            actor_id,
                            ability_name: ab_name.clone(),
                            target_ids: targets.clone(),
                            priority_key: prio.clone(),
                            skill_type: "FollowUp".to_string(),
                            attack_type: "Insert".to_string(),
                            dynamic_values: dvals.clone(),
                            custom_strings: dstrs.clone(),
                            abort_behavior_flags: abort_behavior_flags.clone(),
                            active_predicate: active_predicate.clone(),
                            pred_ctx: Some(pctx),
                            allow_limbo,
                        });
                    }
                } else if map.contains_key("SkillIndex") {
                    let sk_idx = self.eval_dynamic_value(map.get("SkillIndex"), ctx, 0.0).round() as isize;
                    if sk_idx >= 0 {
                        let idx = sk_idx as usize;
                        for actor_id in actors {
                            if actor_id == "__LEVEL__" {
                                continue;
                            }
                            let entry = self
                                .entity_skill_lists
                                .get(&actor_id)
                                .and_then(|list| list.get(idx))
                                .cloned();
                            if let Some((entry_ab, sk_type)) = entry {
                                if !entry_ab.is_empty() {
                                    if let Some(limit) = pre_check_limit {
                                        let cur = self.count_pending_actions(&actor_id, &entry_ab);
                                        if cur >= limit {
                                            continue;
                                        }
                                    }
                                    let st = if sk_type.is_empty() {
                                        "Elation".to_string()
                                    } else {
                                        sk_type
                                    };
                                    let mut pctx = ctx.clone();
                                    pctx.param_entity_id = Some(actor_id.clone());
                                    self.enqueue_insert_ability(PendingInsertAbility {
                                        actor_id,
                                        ability_name: entry_ab,
                                        target_ids: targets.clone(),
                                        priority_key: prio.clone(),
                                        skill_type: st.clone(),
                                        attack_type: st,
                                        dynamic_values: dvals.clone(),
                                        custom_strings: dstrs.clone(),
                                        abort_behavior_flags: abort_behavior_flags.clone(),
                                        active_predicate: active_predicate.clone(),
                                        pred_ctx: Some(pctx),
                                        allow_limbo,
                                    });
                                }
                            }
                        }
                    }
                } else if let Some(st) = map.get("SkillType").and_then(Value::as_str) {
                    let act_kind_opt = match st {
                        "ControlSkill01" => Some(ActionKind::Basic),
                        "ControlSkill02" => Some(ActionKind::Skill),
                        "ControlSkill03" => Some(ActionKind::Ultimate),
                        _ => None,
                    };
                    if let Some(act_kind) = act_kind_opt {
                        let can_insert_ultra_skill = map
                            .get("CanInsertUltraSkill")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let cat = if map.get("AutoCast").and_then(Value::as_bool).unwrap_or(false) {
                            ActionScheduleCategory::AutoSkill
                        } else {
                            ActionScheduleCategory::ImmediateExtraTurn
                        };
                        let custom_tags: Vec<String> = map
                            .get("CustomTags")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .map(|v| str_val(Some(v)))
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            })
                            .unwrap_or_default();
                        let active_pred = map.get("ActivePredicate").cloned();
                        let on_abort = map.get("OnInsertAbort").cloned();
                        for actor_id in actors {
                            if actor_id.is_empty() || actor_id == "__LEVEL__" {
                                continue;
                            }
                            let is_dummy = self
                                .get_entity(&actor_id)
                                .is_some_and(|e| e.is_dummy);
                            let actor_cat = if is_dummy {
                                ActionScheduleCategory::ImmediateExtraTurn
                            } else {
                                cat
                            };
                            let ins_name = custom_tags
                                .first()
                                .cloned()
                                .unwrap_or_else(|| format!("{actor_id}_{st}"));
                            if self.diag.trace_enabled {
                                self.diag.delay_diag.push((
                                    self.current_av,
                                    actor_id.clone(),
                                    0.0,
                                    0.0,
                                    format!("insert_act({ins_name})"),
                                    self.current_turn_entity.clone().unwrap_or_default(),
                                    targets.clone(),
                                ));
                            }
                            self.enqueue_insert_action(PendingInsertAction {
                                actor_id,
                                name: ins_name,
                                action_kind: act_kind,
                                category: actor_cat,
                                target_ids: targets.clone(),
                                custom_tags: custom_tags.clone(),
                                active_predicate: active_pred.clone(),
                                on_insert_abort: on_abort.clone(),
                                pred_ctx: ctx.clone(),
                                abort_on_wave_clear: false,
                                emit_insert_events: true,
                                can_insert_ultra_skill,
                            });
                        }
                    }
                } else {
                    let custom_tags: Vec<String> = map
                        .get("CustomTags")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .map(|v| str_val(Some(v)))
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    let raw_prio = map
                        .get("InsertActionPriority")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let ins_cat = if raw_prio == "Character_ChainSkill" {
                        ActionScheduleCategory::ImmediateExtraTurn
                    } else {
                        ActionScheduleCategory::ReservedExtraTurn
                    };
                    let can_insert_ultra_skill = map
                        .get("CanInsertUltraSkill")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let active_pred = map.get("ActivePredicate").cloned();
                    let on_abort = map.get("OnInsertAbort").cloned();
                    for actor_id in actors {
                        if actor_id.is_empty() || actor_id == "__LEVEL__" {
                            continue;
                        }
                        let ins_name = custom_tags
                            .first()
                            .cloned()
                            .unwrap_or_else(|| format!("{actor_id}_InsertAction"));
                        if let Some(limit) = pre_check_limit {
                            if self.count_pending_actions(&actor_id, &ins_name) >= limit {
                                continue;
                            }
                        }
                        let is_dummy = self
                            .get_entity(&actor_id)
                            .is_some_and(|e| e.is_dummy);
                        let actor_cat = if is_dummy {
                            ActionScheduleCategory::ImmediateExtraTurn
                        } else {
                            ins_cat
                        };
                        self.enqueue_insert_action(PendingInsertAction {
                            actor_id,
                            name: ins_name,
                            action_kind: ActionKind::Basic,
                            category: actor_cat,
                            target_ids: targets.clone(),
                            custom_tags: custom_tags.clone(),
                            active_predicate: active_pred.clone(),
                            on_insert_abort: on_abort.clone(),
                            pred_ctx: ctx.clone(),
                            abort_on_wave_clear: true,
                            emit_insert_events: true,
                            can_insert_ultra_skill,
                        });
                    }
                }
            }
            "AbortInsertAbility" => {
                self.sync_views_fast();
                let ab_name = str_val(map.get("AbilityName"));
                let tgt_spec = map.get("TargetFilter").or_else(|| map.get("TargetType"));
                let targets = tgt_spec.map(|spec| resolve_target_type(self, Some(spec), ctx));
                if !ab_name.is_empty() {
                    self.abort_pending_actions(targets.as_deref(), &ab_name)?;
                }
            }
            "ExitBreakState" | "ResetStance" => {
                self.sync_views_fast();
                let forbid_when_empty = map
                    .get("ForbidWhenEmpty")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                for tid in targets {
                    let was_broken = self
                        .get_entity_mut(&tid)
                        .map(|e| {
                            if forbid_when_empty && e.current_toughness <= 0.0 {
                                return false;
                            }
                            let wb = e.is_broken || e.current_toughness <= 0.0;
                            e.is_broken = false;
                            e.current_toughness = e.max_toughness;
                            e.current_stance_count = e.max_stance_count.max(1);
                            if wb {
                                if let Some(saved_tdr) =
                                    e.phase_saved_toughness_dmg_reduction.take()
                                {
                                    e.toughness_dmg_reduction = saved_tdr;
                                }
                            }
                            wb
                        })
                        .unwrap_or(false);
                    if was_broken {
                        let mut br_ctx = ExecutionContext::new(tid.clone(), "");
                        br_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnEndBreak", Some(&tid), &mut br_ctx)?;
                        self.dispatch_event("OnListenEndBreak", None, &mut br_ctx)?;
                    }
                }
            }
            "PGFAJJBCMDK" => {}
            "SetStanceCount" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    Vec::new()
                };
                if targets.is_empty() {
                    let fb = ctx
                        .modifier_owner_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&ctx.caster_id)
                        .to_string();
                    if !fb.is_empty() {
                        targets.push(fb);
                    }
                }
                let cnt_spec = map
                    .get("StanceCount")
                    .or_else(|| map.get("Count"))
                    .or_else(|| map.get("Value"));
                let explicit_cnt = cnt_spec
                    .map(|v| (self.eval_dynamic_num(v, ctx, 1.0).round() as i32).max(0));
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if let Some(cnt) = explicit_cnt {
                            e.current_stance_count = cnt;
                            if cnt > 0 {
                                e.max_stance_count = e.max_stance_count.max(1).max(cnt);
                            }
                        } else {
                            e.current_stance_count = e.max_stance_count.max(1);
                        }
                    }
                }
            }
            "TriggerStanceCountDown" => {
                // 1-to-1 with Python stage_ops.py::_op_trigger_stance_count_down + enemy_port.py::break_entity_toughness_and_deduct_hp
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                for tid in targets {
                    let Some((cur_hp, max_t, tgt_lvl, q_res)) = self.get_entity(&tid).map(|e| {
                        (
                            e.current_hp,
                            e.max_toughness,
                            e.level.max(1),
                            e.damage_res.get("Quantum").copied().unwrap_or(0.0),
                        )
                    }) else {
                        continue;
                    };
                    if cur_hp <= 0.0 {
                        continue;
                    }
                    let (break_dmg, b_base, b_def_shred, b_vuln) = if max_t > 0.0 {
                        let base_break = crate::damage::avatar_break_base_damage(tgt_lvl);
                        let atk_lvl = tgt_lvl as f64;
                        let def_shred = self.calculate_entity_stat(&tid, StatType::DefShred, false, None);
                        let def_mult = (atk_lvl + 20.0)
                            / ((atk_lvl + 20.0) * (1.0 - def_shred).max(0.0) + (atk_lvl + 20.0));
                        let res_mult = (1.0 - q_res).max(0.0);
                        let vuln_mult =
                            1.0 + self.calculate_entity_stat(&tid, StatType::Vulnerability, false, None);
                        (
                            base_break * 0.5 * (0.5 + max_t / 120.0) * def_mult * res_mult * vuln_mult * 0.9,
                            base_break,
                            def_shred,
                            vuln_mult,
                        )
                    } else {
                        (0.0, 0.0, 0.0, 1.0)
                    };
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.current_toughness = 0.0;
                        e.is_broken = true;
                        e.current_hp = (e.current_hp - break_dmg).max(0.0);
                        if e.distance_remaining < 1e9 {
                            e.distance_remaining += 2500.0;
                        }
                    }
                    if self.diag.trace_enabled {
                        self.diag.delay_diag.push((
                            self.current_av,
                            tid.clone(),
                            cur_hp,
                            (cur_hp - break_dmg).max(0.0),
                            format!("stance_cd(lvl={tgt_lvl},base={b_base:.1},ds={b_def_shred:.3},qr={q_res:.3},vm={b_vuln:.3},brk_dmg={break_dmg:.1})"),
                            self.current_turn_entity.clone().unwrap_or_default(),
                            Vec::new(),
                        ));
                    }
                }
            }
            "OOCOGGMJLBN" => {
                // InitSingleBlock (1-to-1 with Python stage_ops.py::_op_init_single_block)
                let val = self
                    .eval_dynamic_value(map.get("MCNPMDPMCKM"), ctx, 0.0)
                    .max(0.0);
                if val > 0.0 {
                    if let Some(muid) = ctx.modifier_uid {
                        let owner_id_opt = self
                            .modifier_engine
                            .get_modifier_mut_preserving_flags(muid)
                            .map(|m| {
                            m.single_block_max = val;
                            m.single_block_cur = val;
                            m.dynamic_values.insert(2124040366, val);
                            m.dynamic_values.insert(-276442507, val);
                            m.owner_id.clone()
                        });
                        if let Some(owner_id) = owner_id_opt {
                            let saved_tdr = if let Some(e) = self.get_entity_mut(&owner_id) {
                                e.barrier_guarded = true;
                                e.toughness_locked = true;
                                if e.monster_phase >= 2 {
                                    let s = e
                                        .phase_saved_toughness_dmg_reduction
                                        .unwrap_or(e.toughness_dmg_reduction);
                                    e.toughness_dmg_reduction = 0.0;
                                    Some(s)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            if let Some(s) = saved_tdr {
                                if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                    m.saved_toughness_dmg_reduction = Some(s);
                                }
                            }
                            if self.diag.trace_enabled {
                                self.diag.delay_diag.push((
                                    self.current_av,
                                    owner_id,
                                    0.0,
                                    val,
                                    format!("sb_init({val:.1})"),
                                    self.current_turn_entity.clone().unwrap_or_default(),
                                    Vec::new(),
                                ));
                            }
                        }
                    }
                }
            }
            "SetMonsterPhase" => {
                self.sync_views_fast();
                let mode = map
                    .get("SetMode")
                    .or_else(|| map.get("Mode"))
                    .and_then(Value::as_str)
                    .unwrap_or("Set");
                let val_spec = map
                    .get("PhaseValue")
                    .or_else(|| map.get("PhaseNum"))
                    .or_else(|| map.get("Value"));
                let val = if val_spec.is_some() {
                    Some(self.eval_dynamic_value(val_spec, ctx, 1.0).round() as i32)
                } else if mode == "Set" {
                    Some(1)
                } else {
                    None
                };
                let mut targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx.caster_id.clone()]
                };
                if targets.is_empty() {
                    targets.push(ctx.caster_id.clone());
                }
                for tid in targets {
                    let Some((old_phase, max_phase, old_hp, was_broken_before, was_limbo_before)) = self
                        .get_entity(&tid)
                        .map(|e| {
                            (
                                e.monster_phase.max(1),
                                e.max_phase.max(e.phase_max_hps.len() as i32).max(1),
                                e.current_hp,
                                e.is_broken,
                                e.vm_limbo_pending,
                            )
                        })
                    else {
                        continue;
                    };
                    let new_phase = if mode == "Set" {
                        val.unwrap_or(1).max(1)
                    } else {
                        (old_phase + 1).clamp(1, max_phase)
                    };
                    if new_phase == old_phase {
                        continue;
                    }

                    let mut new_hp = old_hp;
                    let mut now_broken = was_broken_before;
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.monster_phase = new_phase;
                        e.hp_lock_ratio = 0.0;
                        e.locked_hp_thresholds.remove("__lock_hp_stage__");
                        e.vm_limbo_pending = false;
                        let idx = (new_phase - 1) as usize;
                        if new_phase >= 1 && idx < e.phase_max_hps.len() {
                            let ph_hp = e.phase_max_hps[idx];
                            e.base_max_hp = ph_hp;
                            e.current_hp = ph_hp;
                            new_hp = ph_hp;
                            if idx < e.phase_max_toughnesses.len() {
                                let new_t = e.phase_max_toughnesses[idx];
                                if new_t > 0.0 {
                                    let old_t = e.max_toughness;
                                    e.max_toughness = new_t;
                                    if old_t > 0.0
                                        && e.max_red_stance > 0.0
                                        && (new_t - old_t).abs() > 1e-6
                                    {
                                        e.max_red_stance *= new_t / old_t;
                                    }
                                }
                            }
                            let was_broken_stance = e.is_broken || e.current_toughness <= 0.0;
                            e.is_broken = false;
                            e.current_toughness = e.max_toughness;
                            e.current_stance_count = e.max_stance_count.max(1);
                            if e.max_red_stance > 0.0 {
                                e.current_red_stance = e.max_red_stance;
                            }
                            if new_phase >= 2 && was_broken_stance {
                                if e.phase_saved_toughness_dmg_reduction.is_none() {
                                    e.phase_saved_toughness_dmg_reduction =
                                        Some(e.toughness_dmg_reduction);
                                }
                                e.toughness_dmg_reduction = 0.0;
                            }
                        } else {
                            e.current_hp = e.base_max_hp;
                            new_hp = e.current_hp;
                            e.is_broken = false;
                            e.current_toughness = e.max_toughness;
                            e.current_stance_count = e.max_stance_count.max(1);
                        }
                        now_broken = e.is_broken;
                    }
                    self.sync_views_fast();
                    if was_broken_before && !now_broken {
                        if was_limbo_before {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.current_hp = old_hp;
                                e.vm_limbo_pending = true;
                            }
                            self.sync_views_fast();
                        }
                        let mut br_ctx = ExecutionContext::new(tid.clone(), "");
                        br_ctx.param_entity_id = Some(tid.clone());
                        let br_res = self
                            .dispatch_event("OnEndBreak", Some(&tid), &mut br_ctx)
                            .and_then(|_| self.dispatch_event("OnListenEndBreak", None, &mut br_ctx));
                        if was_limbo_before {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.current_hp = new_hp;
                                e.vm_limbo_pending = false;
                            }
                            self.sync_views_fast();
                        }
                        br_res?;
                    }
                    self.sync_hp_shared_subtargets(&tid);
                    if new_hp > old_hp + 1e-6 {
                        let delta_hp = new_hp - old_hp;
                        let mut hp_ctx = ExecutionContext::new(tid.clone(), "");
                        hp_ctx.param_entity_id = Some(tid.clone());
                        hp_ctx.change_value = delta_hp;
                        self.dispatch_event("OnHPChange", Some(&tid), &mut hp_ctx)?;
                        self.dispatch_event("OnListenHPChange", None, &mut hp_ctx)?;
                    }
                    if was_limbo_before {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.current_hp = old_hp;
                            e.vm_limbo_pending = true;
                        }
                        self.sync_views_fast();
                    }
                    let mut ph_ctx = ExecutionContext::new(tid.clone(), "");
                    ph_ctx.param_entity_id = Some(tid.clone());
                    let ph_res = self
                        .dispatch_event("OnMonsterPhaseChanged", Some(&tid), &mut ph_ctx)
                        .and_then(|_| self.dispatch_event("OnListenMonsterPhaseChanged", None, &mut ph_ctx));
                    if was_limbo_before {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.current_hp = new_hp;
                            e.vm_limbo_pending = false;
                        }
                        self.sync_views_fast();
                    }
                    ph_res?;
                    self.recompute_dirty_hp_ratio(&tid)?;
                }
            }
            "SetEntityActionState" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let active = map
                    .get("ActionState")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let uname = map
                    .get("UniqueName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("__default__")
                    .to_string();
                let cur_turn = self.current_turn_entity.clone();
                for tid in targets {
                    let is_cur_turn = cur_turn.as_deref() == Some(tid.as_str());
                    let mut remove_from_ready = false;
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !active {
                            if e.action_state_false_keys.is_empty()
                                && !is_cur_turn
                                && e.distance_remaining < 1e11
                            {
                                e.saved_distance_before_action_state_false =
                                    Some(e.distance_remaining);
                            }
                            e.action_state_false_keys.insert(uname.clone());
                            e.distance_remaining = 1e12;
                            if !is_cur_turn {
                                remove_from_ready = true;
                            }
                        } else {
                            e.action_state_false_keys.remove(&uname);
                            if e.action_state_false_keys.is_empty()
                                && e.distance_remaining >= 1e11
                            {
                                e.distance_remaining = e
                                    .saved_distance_before_action_state_false
                                    .take()
                                    .unwrap_or(10000.0);
                            }
                        }
                    }
                    if remove_from_ready {
                        self.ready_queue.retain(|n| n != &tid);
                        self.natural_due_names.remove(&tid);
                    }
                }
            }
            "AttachEntityDeparted" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.is_departed && e.distance_remaining < 1e11 {
                            e.saved_distance_before_departed = Some(e.distance_remaining);
                        }
                        e.is_departed = true;
                    }
                    self.ready_queue.retain(|n| n != &tid);
                    self.natural_due_names.remove(&tid);
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.attached_departed = true;
                            m.attached_departed_targets.insert(tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_departed = true;
                    }
                }
            }
            "AttachEntityUnselectable" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.is_unselectable = true;
                    }
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.attached_unselectable = true;
                            m.attached_unselectable_targets.insert(tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_unselectable = true;
                    }
                }
            }
            "RemoveEntityFromTeamFormation"
            | "AddEntityToTeamFormation" => {
                self.sync_views_fast();
                let remove = map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.RemoveEntityFromTeamFormation");
                let fallback_spec = serde_json::json!({
                    "Alias": if ctx.modifier_owner_id.is_some() { "ModifierOwnerEntity" } else { "Caster" }
                });
                let targets = resolve_target_type(
                    self,
                    Some(map.get("TargetType").unwrap_or(&fallback_spec)),
                    ctx,
                );
                for tid in targets {
                    if remove {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.not_in_formation = true;
                            e.is_unselectable = true;
                            e.formation_index = None;
                        }
                    } else {
                        let has_other_unsel = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .any(|uid| {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| !m.destroyed && m.attached_unselectable)
                            });
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.not_in_formation = false;
                            if !has_other_unsel && !e.static_unselectable && !e.is_stage_controller {
                                e.is_unselectable = false;
                            }
                        }
                    }
                }
            }
            "SetCharacterFormation" => {
                let ftype = map.get("Type").and_then(Value::as_str).unwrap_or("");
                let is_active = map.get("IsActive").and_then(Value::as_bool);
                if !matches!(ftype, "Anchor" | "Follow" | "Fixed")
                    && is_active != Some(false)
                    && map.get("TeamFormationIndex").is_some_and(|v| !v.is_null())
                {
                    self.sync_views_fast();
                    let fidx = self
                        .eval_dynamic_value(map.get("TeamFormationIndex"), ctx, 0.0)
                        .round_ties_even() as i32;
                    let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                    for tid in targets {
                        let has_other_unsel = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .any(|uid| {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| !m.destroyed && m.attached_unselectable)
                            });
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.not_in_formation = false;
                            e.formation_index = Some(fidx);
                            if !has_other_unsel && !e.static_unselectable && !e.is_stage_controller {
                                e.is_unselectable = false;
                            }
                        }
                    }
                }
            }
            "StackCustomUnselectable" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let mut team_tokens: Vec<String> = Vec::new();
                if let Some(raw_tt) = map.get("TeamTypes").or_else(|| map.get("Team")) {
                    match raw_tt {
                        Value::Array(arr) => {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    let st = s.trim();
                                    if !st.is_empty() {
                                        team_tokens.push(st.to_string());
                                    }
                                }
                            }
                        }
                        Value::String(raw_str) => {
                            let mut matched_known = false;
                            for tok in ["TeamLight", "TeamDark", "TeamNeutral", "All"] {
                                if raw_str.contains(tok) {
                                    team_tokens.push(tok.to_string());
                                    matched_known = true;
                                }
                            }
                            if !matched_known {
                                for part in raw_str.split(|c: char| c == ',' || c == '|' || c.is_whitespace()) {
                                    let st = part.trim();
                                    if !st.is_empty() {
                                        team_tokens.push(st.to_string());
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let has_light = team_tokens.iter().any(|t| t == "TeamLight");
                let has_dark = team_tokens.iter().any(|t| t == "TeamDark");
                let has_all = team_tokens.iter().any(|t| t == "All");
                let is_global = team_tokens.is_empty() || has_all || (has_light && has_dark);
                let scoped_teams: Vec<String> = team_tokens
                    .into_iter()
                    .filter(|t| t == "TeamLight" || t == "TeamDark" || t == "TeamNeutral")
                    .collect();
                for tid in targets {
                    if is_global {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.is_unselectable = true;
                        }
                        if let Some(uid) = ctx.modifier_uid {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                                m.attached_unselectable = true;
                                m.attached_unselectable_targets.insert(tid);
                            }
                        } else if let Some(e) = self.get_entity_mut(&tid) {
                            e.static_unselectable = true;
                        }
                    } else if !scoped_teams.is_empty() {
                        for team in &scoped_teams {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.unselectable_by_teams.insert(team.clone());
                            }
                            self.mark_views_dirty();
                            if let Some(uid) = ctx.modifier_uid {
                                if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                                    m.attached_unselectable_team_entries
                                        .push((tid.clone(), team.clone()));
                                }
                            } else if let Some(e) = self.get_entity_mut(&tid) {
                                e.static_unselectable_by_teams.insert(team.clone());
                            }
                        }
                    }
                }
            }
            "SetActionDelay" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let has_norm = map.contains_key("NormalizedValue");
                let raw = self.eval_dynamic_value(
                    map.get("NormalizedValue")
                        .or_else(|| map.get("DelayValue"))
                        .or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                let multi_target = targets.len() > 1;
                let mut multi_batch: Vec<String> = Vec::new();
                let mut multi_prev_av: FxHashMap<String, f64> = FxHashMap::default();
                for tid in targets {
                    let spd = self.calculate_entity_stat(&tid, StatType::Speed, false, None);
                    let (old_dist, is_alive_ent) = self
                        .get_entity(&tid)
                        .map(|e| (e.distance_remaining, e.current_hp > 0.0 || e.is_infinite_hp))
                        .unwrap_or((0.0, false));
                    let prev_av = if spd > 0.0 { old_dist / spd } else { 0.0 };
                    let dist = if has_norm {
                        (raw * 10000.0).max(0.0)
                    } else {
                        (raw * 10.0 * spd).max(0.0)
                    };
                    let is_cur_turn = self.current_turn_entity.as_deref() == Some(tid.as_str());
                    if dist <= 1e-6 {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.distance_remaining = 0.0;
                        }
                        if is_cur_turn {
                            self.pending_turn_set_delay_dist = None;
                        }
                        if is_alive_ent && !self.ready_queue.iter().any(|n| n == &tid) {
                            self.natural_due_names.remove(&tid);
                            let (batch_ids, batch_prev_av) = if multi_target {
                                (&mut multi_batch, &mut multi_prev_av)
                            } else {
                                (&mut ctx.set_delay_zero_batch, &mut ctx.set_delay_zero_prev_av)
                            };
                            batch_prev_av.entry(tid.clone()).or_insert(prev_av);
                            batch_ids.push(tid.clone());
                            let batch_set: FxHashSet<&str> =
                                batch_ids.iter().map(String::as_str).collect();
                            let mut rest: Vec<String> = Vec::new();
                            let mut batch_in_rq: Vec<String> = Vec::new();
                            for name in self.ready_queue.drain(..) {
                                if batch_set.contains(name.as_str()) {
                                    batch_in_rq.push(name);
                                } else {
                                    rest.push(name);
                                }
                            }
                            batch_in_rq.push(tid.clone());
                            let sort_keys: FxHashMap<String, (i64, f64, usize)> = batch_in_rq
                                .iter()
                                .map(|name| {
                                    let pav = batch_prev_av.get(name).copied().unwrap_or(0.0);
                                    let pav_r4 = (pav * 10000.0).round() as i64;
                                    let es = self.calculate_entity_stat(name, StatType::Speed, false, None);
                                    let seq = self.get_entity(name).map(|e| e.spawn_seq).unwrap_or(0);
                                    (name.clone(), (pav_r4, -es, seq))
                                })
                                .collect();
                            batch_in_rq.sort_by(|a, b| {
                                let ka = sort_keys[a];
                                let kb = sort_keys[b];
                                ka.0.cmp(&kb.0)
                                    .then_with(|| ka.1.total_cmp(&kb.1))
                                    .then_with(|| ka.2.cmp(&kb.2))
                            });
                            batch_in_rq.extend(rest);
                            self.ready_queue = batch_in_rq;
                            if self.diag.trace_enabled {
                                self.diag.delay_diag.push((
                                    self.current_av,
                                    tid.clone(),
                                    old_dist,
                                    0.0,
                                    "notify_jump".to_string(),
                                    self.current_turn_entity.clone().unwrap_or_default(),
                                    self.ready_queue.clone(),
                                ));
                            }
                        }
                    } else if is_cur_turn {
                        self.pending_turn_set_delay_dist = Some(dist);
                    } else {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.distance_remaining = dist;
                        }
                        self.ready_queue.retain(|n| n != &tid);
                        self.natural_due_names.remove(&tid);
                    }
                }
            }

            // ==================== Obfuscated V2 Ops (Elation / Invasion) ====================
            "DIHCJLDIMNA" => {
                self.sync_views_fast();
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let owner = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(&ctx.caster_id);
                let qtype = map.get("PICEOEEKCIN").and_then(Value::as_str);
                let val = self.elation_points_for_query(owner, qtype);
                let mut write_spec = serde_json::Map::new();
                if let Some(sc) = map.get("AMEKHLANFKP") {
                    write_spec.insert("ContextScope".to_string(), sc.clone());
                }
                if let Some(tt) = map.get("HILNFHCPEAD") {
                    write_spec.insert("TargetType".to_string(), tt.clone());
                }
                self.write_dynamic_scoped(&write_spec, ctx, kh, val)?;
            }
            "JDOLDFECMPL" => {
                let val = self.eval_dynamic_value(map.get("AJHHCOHFIFA"), ctx, 0.0);
                let mode = map.get("FKCKKFALPBK").and_then(Value::as_str).unwrap_or("");
                match mode {
                    "DADCFBHGLOH" => self.modify_elation_points(val, true)?,
                    "NOKLNMBGACJ" => self.modify_elation_points(-val, false)?,
                    _ => self.modify_elation_points(val, false)?,
                }
            }
            "IJJGPIPMNAE" => {
                let idx = self
                    .eval_dynamic_value(map.get("DKJFDABPLCO"), ctx, 0.0)
                    .round_ties_even()
                    .max(0.0) as usize;
                let val = self.invasion_monster_params.get(idx).copied().unwrap_or(0.0);
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                if let Some(uid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.dynamic_values.insert(kh, val);
                    }
                }
                if let Some(olp) = map.get("OLPAJJAEEHH") {
                    self.sync_views_fast();
                    for tid in resolve_target_type(self, Some(olp), ctx) {
                        self.entity_dynamics.insert((tid, kh), val);
                    }
                }
            }
            "HGHNFLIFOGP" | "LMKKFPJBAFD" => {}
            "ELLFLJKDCAE" => {
                self.sync_views_fast();
                let raw_targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                let excl_flags: Vec<String> = map
                    .get("HMOBDKGBECE")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();

                let mut candidates: Vec<PendingElationUnit> = Vec::new();
                for (idx, tid) in raw_targets.into_iter().enumerate() {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    let Some(ent) = self.get_entity(&tid) else {
                        continue;
                    };
                    if ent.current_hp <= 0.0 && !ent.is_infinite_hp {
                        continue;
                    }
                    if ent.avatar_change_target_id.is_some() && !ent.is_enemy {
                        continue;
                    }
                    if !excl_flags.is_empty()
                        && excl_flags
                            .iter()
                            .any(|f| self.modifier_engine.has_behavior_flag(&tid, f, None))
                    {
                        continue;
                    }
                    let Some(sk_list) = self.entity_elation_skills.get(&tid) else {
                        continue;
                    };
                    let mut chosen_sk: Option<&ElationSkillSpec> = None;
                    let mut first_elation_sk: Option<&ElationSkillSpec> = None;
                    for sk in sk_list {
                        let is_removed = ent
                            .removed_skill_tags
                            .get(&sk.sk_name)
                            .is_some_and(|tags| tags.contains(&(8, 1)));
                        if is_removed {
                            continue;
                        }
                        if first_elation_sk.is_none() {
                            first_elation_sk = Some(sk);
                        }
                        let has_dyn = ent
                            .skill_tags
                            .get(&sk.sk_name)
                            .is_some_and(|tags| tags.contains(&(8, 1)));
                        if has_dyn || sk.has_static_8_1 {
                            chosen_sk = Some(sk);
                            break;
                        }
                    }
                    let Some(sk) = chosen_sk.or(first_elation_sk) else {
                        continue;
                    };
                    if sk.entry_ability.is_empty() {
                        continue;
                    }
                    candidates.push(PendingElationUnit {
                        tid,
                        sk_name: sk.sk_name.clone(),
                        entry_ab: sk.entry_ability.clone(),
                        skill_id: sk.skill_id,
                        sp_base: sk.sp_base,
                        attack_type: sk.attack_type.clone(),
                        prio: sk.priority,
                        orig_idx: idx,
                        target_type: sk.target_type.clone(),
                    });
                }
                candidates.sort_by_key(|u| (u.prio, u.orig_idx));
                let ov_pt = self.eval_dynamic_value(map.get("CKLLHFKPACB"), ctx, -1.0);
                let custom_tag = if let Some(Value::Object(tm)) = map.get("GEIGNKLEOBD") {
                    if tm.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                        let k = tm.get("Key").and_then(Value::as_str).unwrap_or("");
                        ctx.custom_strings.get(k).cloned().unwrap_or_default()
                    } else {
                        str_val(map.get("GEIGNKLEOBD"))
                    }
                } else {
                    str_val(map.get("GEIGNKLEOBD"))
                };

                self.in_elation_time = true;
                self.elation_time_override_points = if ov_pt > 0.0 { ov_pt } else { 0.0 };
                self.elation_time_custom_tag = custom_tag.clone();
                self.elation_time_units = candidates.iter().map(|u| u.tid.clone()).collect();
                let p_strs = if !custom_tag.is_empty() && custom_tag != "-1" {
                    vec![custom_tag]
                } else {
                    Vec::new()
                };
                let mut ev_ctx = ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                ev_ctx.param_entity_id = Some(ctx.caster_id.clone());
                ev_ctx.param_strings = p_strs.clone();
                self.dispatch_event("OnListenElationTimeStart", None, &mut ev_ctx)?;
                self.enqueue_elation_start(ctx.caster_id.clone(), p_strs, candidates)?;
            }
            "NMBCOGABNMC" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                let tid = targets
                    .into_iter()
                    .next()
                    .or_else(|| ctx.param_entity_id.clone())
                    .or_else(|| ctx.modifier_owner_id.clone())
                    .unwrap_or_else(|| ctx.caster_id.clone());
                let base_val = self.eval_dynamic_value(map.get("IHOPFAFJPHF"), ctx, 0.0).max(0.0);
                let prev_pending = self.pending_elation_echo_add;
                self.pending_elation_echo_add = Some(PendingElationEchoAdd {
                    base: base_val,
                    mult: 1.0,
                    bonus: 0.0,
                    flag: false,
                });
                if !tid.is_empty() {
                    let mut ev_ctx = ExecutionContext::new(tid.clone(), ctx.ability_name.clone());
                    ev_ctx.param_entity_id = Some(tid.clone());
                    ev_ctx.change_value = base_val;
                    let res = self.dispatch_event("OnBeforeElationEchoPointBuffAdd", Some(&tid), &mut ev_ctx);
                    if let Err(e) = res {
                        self.pending_elation_echo_add = prev_pending;
                        return Err(e);
                    }
                }
                let pending = self.pending_elation_echo_add.unwrap_or(PendingElationEchoAdd {
                    base: base_val,
                    mult: 1.0,
                    bonus: 0.0,
                    flag: false,
                });
                self.pending_elation_echo_add = prev_pending;
                let mut final_val = (pending.base * pending.mult + pending.bonus).max(0.0);
                if !tid.is_empty() {
                    if let Some(max_cap) = self.get_entity(&tid).and_then(|e| e.elation_echo_point_max) {
                        let cur_echo = self.entity_property(&tid, "ElationEchoPoint");
                        final_val = final_val.min(max_cap - cur_echo).max(0.0);
                    }
                }
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or_else(|| dotnet_hash("_FinalAddValue"));
                if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                    td.insert(kh, final_val);
                } else {
                    ctx.local_dynamics.insert(kh, final_val);
                }
            }
            "DKHNKLPFEJN" => {
                if let Some(mut pending) = self.pending_elation_echo_add {
                    if let Some(fl) = map.get("MFIBFJPLCOG").and_then(Value::as_bool) {
                        pending.flag = fl;
                    }
                    if let Some(m_v) = map.get("EIMIIHEDKFM") {
                        pending.mult *= self.eval_dynamic_value(Some(m_v), ctx, 1.0);
                    }
                    if let Some(b_v) = map.get("PPBNKKKIIIN") {
                        pending.bonus += self.eval_dynamic_value(Some(b_v), ctx, 0.0);
                    }
                    self.pending_elation_echo_add = Some(pending);
                }
            }
            "GDBOEBBNHLP" => {
                let raw_amt = self.eval_dynamic_value(map.get("AHCBJENOJHJ"), ctx, 0.0);
                let amt = raw_amt.max(0.0);
                if amt > 0.0 {
                    self.sync_views_fast();
                    let mut targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                    if targets.is_empty() {
                        targets.push(
                            ctx.modifier_owner_id
                                .clone()
                                .unwrap_or_else(|| ctx.caster_id.clone()),
                        );
                    }
                    let target_mname = map.get("EMFAHIBNJMP").and_then(Value::as_str).unwrap_or("");
                    let echo_hash = dotnet_hash("ElationEchoPoint");
                    for tid in targets {
                        let mut remaining = amt;
                        let uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                        for uid in uids {
                            let (matches_mod, cur_m, has_prop) = {
                                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                                    continue;
                                };
                                if m.destroyed {
                                    continue;
                                }
                                let ok = if !target_mname.is_empty() {
                                    m.name == target_mname
                                } else {
                                    m.behavior_flags.iter().any(|f| f == "ElationEchoPoint")
                                };
                                let cur = m
                                    .dynamic_values
                                    .get(&echo_hash)
                                    .copied()
                                    .or_else(|| m.properties.get("ElationEchoPoint").copied())
                                    .unwrap_or(0.0);
                                let hp = m.properties.contains_key("ElationEchoPoint");
                                (ok, cur, hp)
                            };
                            if !matches_mod || cur_m <= 0.0 {
                                continue;
                            }
                            let take = cur_m.min(remaining);
                            let new_m = (cur_m - take).max(0.0);
                            remaining -= take;
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                                m.dynamic_values.insert(echo_hash, new_m);
                            }
                            self.check_dynamic_value_changes(None, Some(uid), echo_hash, cur_m, new_m)?;
                            let need_prop_sync = has_prop
                                && self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .map(|m| {
                                        !m.destroyed
                                            && (m
                                                .properties
                                                .get("ElationEchoPoint")
                                                .copied()
                                                .unwrap_or(0.0)
                                                - new_m)
                                                .abs()
                                                > 1e-9
                                    })
                                    .unwrap_or(false);
                            if need_prop_sync {
                                self.modifier_engine
                                    .stack_property(uid, "ElationEchoPoint", new_m, false, true);
                                self.modifier_engine.invalidate_stat_cache(&tid);
                                self.check_property_changes(Some(&tid))?;
                            }
                            if new_m <= 1e-9
                                && self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .map(|m| !m.destroyed)
                                    .unwrap_or(false)
                            {
                                self.destroy_modifier_with_lifecycle(uid)?;
                            }
                            if remaining <= 1e-9 {
                                break;
                            }
                        }
                    }
                }
            }
            "GBNPHKMEIHA" => {
                self.sync_views_fast();
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let scope = map.get("AMEKHLANFKP").and_then(Value::as_str).unwrap_or("");
                let val = self.elation_points;
                if scope == "ContextAbility" || scope == "ContextTaskTemplate" {
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, val);
                    } else {
                        ctx.local_dynamics.insert(kh, val);
                    }
                } else {
                    let targets = if map.contains_key("HILNFHCPEAD") {
                        resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                    } else {
                        vec![ctx.caster_id.clone()]
                    };
                    for tid in targets {
                        self.set_entity_dynamic_and_notify(&tid, kh, val)?;
                    }
                }
            }
            "SetDynamicValueByElationTimeSkillCount" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let cnt = self.elation_time_units.len() as f64;
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "EGAIKBNEPOG" => {
                self.sync_views_fast();
                let targets = if map.contains_key("TargetType") || map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(
                        self,
                        map.get("TargetType").or_else(|| map.get("HILNFHCPEAD")),
                        ctx,
                    )
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let sk_key = map.get("CIDCEJCGOGB").and_then(Value::as_str).unwrap_or("").to_string();
                let pairs: Vec<(i32, i32)> = map
                    .get("DCLGGMAEMAO")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|tg| tg.as_object())
                            .map(|tm| {
                                (
                                    tm.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32,
                                    tm.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if let Some(ent) = self.get_entity_mut(&tid) {
                        let tag_vec = ent.skill_tags.entry(sk_key.clone()).or_default();
                        for &pair in &pairs {
                            if !tag_vec.contains(&pair) {
                                tag_vec.push(pair);
                            }
                        }
                        if let Some(rem_vec) = ent.removed_skill_tags.get_mut(&sk_key) {
                            rem_vec.retain(|p| !pairs.contains(p));
                        }
                        self.mark_views_dirty();
                    }
                }
            }
            "DANFCLODJNK" => {
                self.sync_views_fast();
                let targets = if map.contains_key("TargetType") || map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(
                        self,
                        map.get("TargetType").or_else(|| map.get("HILNFHCPEAD")),
                        ctx,
                    )
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let sk_key = map.get("CIDCEJCGOGB").and_then(Value::as_str).unwrap_or("").to_string();
                let pairs: Vec<(i32, i32)> = map
                    .get("DCLGGMAEMAO")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|tg| tg.as_object())
                            .map(|tm| {
                                (
                                    tm.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32,
                                    tm.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if let Some(ent) = self.get_entity_mut(&tid) {
                        if let Some(tag_vec) = ent.skill_tags.get_mut(&sk_key) {
                            tag_vec.retain(|p| !pairs.contains(p));
                        }
                        let rem_vec = ent.removed_skill_tags.entry(sk_key.clone()).or_default();
                        for &pair in &pairs {
                            if !rem_vec.contains(&pair) {
                                rem_vec.push(pair);
                            }
                        }
                        self.mark_views_dirty();
                    }
                }
            }

            "SetModifierValue" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .as_deref()
                        .unwrap_or(&ctx.caster_id)
                        .to_string()]
                };
                let mname = str_val(map.get("ModifierName"));
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Set");
                let vtype = map
                    .get("ValueType")
                    .and_then(Value::as_str)
                    .unwrap_or("Layer");
                let def_val = if mfunc == "Add" { -1.0 } else { 0.0 };
                let val = self.eval_dynamic_value(map.get("Value"), ctx, def_val);
                let mut uids_to_modify: Vec<u64> = Vec::new();
                if mname == "ParamModifier" {
                    if let Some(cb_uid) = ctx.callback_modifier_uid {
                        uids_to_modify.push(cb_uid);
                    }
                } else {
                    for tid in &targets {
                        if mname.is_empty() {
                            if let Some(u) = ctx.modifier_uid {
                                uids_to_modify.push(u);
                            }
                        } else {
                            uids_to_modify.extend(
                                self.modifier_engine
                                    .get_owner_modifier_uids(tid, Some(&mname)),
                            );
                        }
                    }
                }
                let mut to_destroy: Vec<u64> = Vec::new();
                for uid in uids_to_modify {
                    if let Some(m) = self.modifier_engine.by_uid.get_mut(&uid) {
                        if vtype == "LifeTime" {
                            match mfunc {
                                "Add" => m.life_time = Some(m.life_time.unwrap_or(0.0) + val),
                                "Sub" | "Minus" => {
                                    m.life_time = Some((m.life_time.unwrap_or(0.0) - val).max(0.0))
                                }
                                _ => m.life_time = if val < 0.0 { None } else { Some(val) },
                            }
                        } else if vtype == "Layer" {
                            let new_layer = match mfunc {
                                "Add" => (m.layer as f64 + val).round().max(0.0) as i32,
                                "Sub" | "Minus" => (m.layer as f64 - val).round().max(0.0) as i32,
                                _ => val.round().max(0.0) as i32,
                            };
                            m.layer = new_layer;
                            if mfunc != "Set"
                                && m.layer <= 0
                                && !m.behavior_flags.contains("RetainCountZero")
                            {
                                to_destroy.push(uid);
                            }
                        }
                    }
                }
                for uid in to_destroy {
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
            "LAJIKDENEOO" => {
                self.sync_views_fast();
                let targets = if map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                } else {
                    vec![ctx.caster_id.clone()]
                };
                let kname = str_val(map.get("FHLJGDGMMHK"));
                if !kname.is_empty() {
                    let kh = dotnet_hash(&kname);
                    let delta = self.eval_dynamic_value(map.get("AJHHCOHFIFA"), ctx, 0.0);
                    for tid in targets {
                        if tid.is_empty() {
                            continue;
                        }
                        let cur = self
                            .entity_dynamics
                            .get(&(tid.clone(), kh))
                            .copied()
                            .unwrap_or(0.0);
                        let new_val = (cur + delta).max(0.0);
                        if (new_val - cur).abs() > 1e-12 {
                            self.entity_dynamics.insert((tid.clone(), kh), new_val);
                            self.check_dynamic_value_changes(Some(&tid), None, kh, cur, new_val)?;
                        }
                    }
                }
            }
            "SetDynamicString" => {
                let key = str_val(map.get("DynamicKey").or_else(|| map.get("Key")));
                if !key.is_empty() {
                    let val = if let Some(Value::Object(vo)) = map.get("Value") {
                        if vo.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                            let ck = str_val(vo.get("Key"));
                            ctx.custom_strings.get(&ck).cloned().unwrap_or_default()
                        } else {
                            str_val(map.get("Value"))
                        }
                    } else {
                        str_val(map.get("Value"))
                    };
                    ctx.custom_strings.insert(key.clone(), val.clone());
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.by_uid.get_mut(&uid) {
                            m.custom_strings.insert(key, val);
                        }
                    }
                }
            }
            "TriggerSkipDeadHandler" => {
                if !self.pending_skip_dead_enemies.is_empty() {
                    let skip_batch = std::mem::take(&mut self.pending_skip_dead_enemies);
                    for item in skip_batch {
                        if !self.pending_dying_entities.iter().any(|x| x.0 == item.0) {
                            self.pending_dying_entities.push(item);
                        }
                    }
                }
                let mut finalized_dead: Vec<String> = Vec::new();
                self.drain_dying_entities(&mut finalized_dead)?;
                for dead_tid in finalized_dead {
                    let still_dead = self
                        .get_entity(&dead_tid)
                        .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
                    if still_dead {
                        let is_memosprite = self.get_entity(&dead_tid).is_some_and(|e| e.is_memosprite);
                        self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
                        if is_memosprite && self.current_turn_entity.as_deref() == Some(dead_tid.as_str()) {
                            self.current_turn_entity = None;
                        }
                    }
                }
            }
            "NIEELAKBEKI" => {
                self.sync_views_fast();
                let aid_i = map
                    .get("ACCJKGEKHKP")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .round_ties_even() as i64;
                let prop = str_val(map.get("FODBMMCKAEN"));
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let mut val = 0.0;
                if aid_i > 0 {
                    let aid = aid_i as u32;
                    let found_name = self
                        .entities
                        .iter()
                        .find(|e| {
                            !e.is_enemy
                                && !e.is_memosprite
                                && !e.is_countdown
                                && e.avatar_id == aid
                        })
                        .map(|e| e.name.clone());
                    if let Some(ent_name) = found_name {
                        val = self.read_property_mut(&ent_name, &prop);
                    } else if self.appended_global_avatar_ids.contains(&aid) {
                        val = self
                            .appended_global_avatar_props
                            .get(&aid)
                            .and_then(|m| m.get(&prop))
                            .copied()
                            .unwrap_or(0.0);
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicEntityParam" => {
                self.sync_views_fast();
                let key = str_val(map.get("DynamicKey"));
                let mut owners = resolve_target_type(self, map.get("ReadTargetType"), ctx);
                if owners.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .as_deref()
                        .unwrap_or(ctx.caster_id.as_str());
                    if !fallback.is_empty() {
                        owners.push(fallback.to_string());
                    }
                }
                let param_spec = map.get("ParamTargetType");
                let alias = param_spec
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("Alias"))
                    .and_then(Value::as_str);
                let vals = if param_spec.is_none() || alias == Some("None") {
                    Vec::new()
                } else {
                    resolve_target_type(self, param_spec, ctx)
                };
                if !key.is_empty() {
                    for oid in owners {
                        if oid.is_empty() {
                            continue;
                        }
                        if vals.is_empty() {
                            self.dynamic_entity_params.remove(&(oid, key.clone()));
                        } else {
                            self.dynamic_entity_params
                                .insert((oid, key.clone()), vals.clone());
                        }
                    }
                }
            }
            "DestroyBattleCharacter" => {
                self.sync_views_fast();
                let uniq = map
                    .get("CharacterUniqueName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let targets: Vec<String> = if !uniq.is_empty() {
                    let mut t = self
                        .named_targets_map
                        .get(&uniq)
                        .cloned()
                        .unwrap_or_default();
                    if t.is_empty() && self.get_entity(&uniq).is_some() {
                        t.push(uniq.clone());
                    }
                    t
                } else if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    Vec::new()
                };
                for tid in targets {
                    let mut should_remove = false;
                    if let Some(ent) = self.get_entity_mut(&tid) {
                        ent.current_hp = 0.0;
                        should_remove = (ent.is_battle_event || ent.is_countdown)
                            && self.current_turn_entity.as_deref() != Some(tid.as_str());
                    }
                    self.destroy_all_modifiers_with_lifecycle(&tid)?;
                    self.ready_queue.retain(|x| x != &tid);
                    self.natural_due_names.remove(&tid);
                    if should_remove {
                        self.entities.retain(|e| e.name != tid);
                        self.mark_entities_dirty();
                    }
                    let keys: Vec<String> = self.named_targets_map.keys().cloned().collect();
                    for k in keys {
                        if let Some(v) = self.named_targets_map.get_mut(&k) {
                            v.retain(|x| x != &tid);
                            if v.is_empty() {
                                self.named_targets_map.remove(&k);
                            }
                        }
                    }
                }
                if !uniq.is_empty() {
                    self.named_targets_map.remove(&uniq);
                }
            }
            "SetDynamicValueByMazeBuffConfig" => {
                if let Some(Value::Object(qlist)) = map.get("QueryList") {
                    for (dk, qspec) in qlist {
                        let Some(Value::Object(qm)) = Some(qspec) else {
                            continue;
                        };
                        let mb_id = qm
                            .get("MazeBuffID")
                            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                            .unwrap_or(0);
                        let idx = qm
                            .get("Index")
                            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                            .unwrap_or(1);
                        let val = self
                            .maze_buff_params
                            .get(&mb_id)
                            .and_then(|pl| {
                                if idx >= 1 && (idx as usize) <= pl.len() {
                                    Some(pl[(idx - 1) as usize])
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0.0);
                        let kh = dotnet_hash(dk);
                        if let Some(muid) = ctx.modifier_uid {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.dynamic_values.insert(kh, val);
                            }
                        }
                        self.write_dynamic_scoped(map, ctx, kh, val)?;
                    }
                }
            }
            "SwitchByCommandType" => {
                self.sync_views_fast();
                let targets = if map.get("TargetType").is_some_and(|v| !v.is_null()) {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    vec![fallback]
                };
                let cmd_type = map
                    .get("CommandType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("ModifySP")
                    .to_string();
                let is_block = !map.get("Enable").and_then(Value::as_bool).unwrap_or(false);
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                        continue;
                    }
                    if let Some(muid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                            let cmd_set = m
                                .attached_blocked_commands
                                .entry(tid.clone())
                                .or_default();
                            if is_block {
                                cmd_set.insert(cmd_type.clone());
                            } else {
                                cmd_set.remove(&cmd_type);
                            }
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        if is_block {
                            e.static_blocked_command_types.insert(cmd_type.clone());
                        } else {
                            e.static_blocked_command_types.remove(&cmd_type);
                        }
                    }
                    self.recompute_entity_blocked_commands(&tid);
                }
            }
            "SetDynamicValueByWorldLevel" => {
                let key = crate::vm::predicates::str_val(
                    map.get("DynamicKey").or_else(|| map.get("Key")),
                );
                let kh = dotnet_hash(&key);
                self.write_dynamic_scoped(map, ctx, kh, 6.0)?;
            }
            "ChangeCharacterRowData" => {
                self.sync_views_fast();
                let targets = if map.get("TargetType").is_some_and(|v| !v.is_null()) {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    vec![fallback]
                };
                let sp_need_set = map
                    .get("SPNeedSet")
                    .filter(|v| !v.is_null())
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 0.0));
                let mut skill_overrides: Vec<(String, Option<f64>, Vec<(usize, f64)>)> = Vec::new();
                if let Some(Value::Array(skills)) = map.get("Skills") {
                    for sk in skills {
                        let Some(skm) = sk.as_object() else {
                            continue;
                        };
                        let tkey = skm
                            .get("TriggerKey")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if tkey.is_empty() {
                            continue;
                        }
                        let sk_sp = skm
                            .get("SPNeedSet")
                            .filter(|v| !v.is_null())
                            .map(|v| self.eval_dynamic_value(Some(v), ctx, 0.0));
                        let mut pmap: Vec<(usize, f64)> = Vec::new();
                        if let Some(Value::Object(raw_plist)) = skm.get("ParamList") {
                            for (raw_k, raw_v) in raw_plist {
                                let Ok(raw_i) = raw_k.parse::<i64>() else {
                                    continue;
                                };
                                let zero_idx = if raw_i >= 1 { (raw_i - 1) as usize } else { 0 };
                                let val = self.eval_dynamic_value(Some(raw_v), ctx, 0.0);
                                pmap.push((zero_idx, val));
                            }
                        }
                        skill_overrides.push((tkey, sk_sp, pmap));
                    }
                }
                for tid in targets {
                    if tid.is_empty() {
                        continue;
                    }
                    if let Some(sp_val) = sp_need_set {
                        self.character_row_sp_need_overrides
                            .insert(tid.clone(), sp_val);
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.max_energy = sp_val;
                        }
                    }
                    let servant_names: Vec<String> = self
                        .entities
                        .iter()
                        .filter(|e| e.master_name.as_deref() == Some(tid.as_str()) && e.name != tid)
                        .map(|e| e.name.clone())
                        .collect();
                    for (tkey, sk_sp, pmap) in &skill_overrides {
                        if let Some(sk_val) = *sk_sp {
                            self.skill_row_sp_need_overrides
                                .insert((tid.clone(), tkey.clone()), sk_val);
                            self.entity_skill_props
                                .entry((tid.clone(), tkey.clone()))
                                .or_default()
                                .insert("SPNeed".to_string(), sk_val);
                            if tkey == "Skill03" && sp_need_set.is_none() {
                                if let Some(e) = self.get_entity_mut(&tid) {
                                    e.max_energy = sk_val;
                                }
                            }
                        }
                        if !pmap.is_empty() {
                            let mut sync_targets = vec![tid.clone()];
                            sync_targets.extend(servant_names.iter().cloned());
                            for st in sync_targets {
                                if let Some(bindings) = self
                                    .skill_param_dyn_bindings
                                    .get(&(st.clone(), tkey.clone()))
                                    .cloned()
                                {
                                    for (b_idx, h) in bindings {
                                        if let Some((_, v)) = pmap.iter().find(|(pi, _)| *pi == b_idx) {
                                            self.set_entity_dynamic_and_notify(&st, h, *v)?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "GBCBJOBGHNO" | "GIFBHKAGPEG" | "MHJOIIOMENF" => {}

            // Known presentation / audited obfuscated no-op tasks vs. truly unhandled tasks.
            _ => {
                if !t.is_empty() && !crate::vm::prunable::is_known_noop_task(t) {
                    *self
                        .unhandled_task_counts
                        .entry(t.to_string())
                        .or_insert(0) += 1;
                    if self.strict_unknown_tasks {
                        return Err(format!("Unimplemented Task type: {t}"));
                    }
                }
            }
        }

        Ok(())
    }


    pub(crate) fn resolve_retarget_matches(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<String>, String> {
        self.sync_views_fast();
        let targets_dying_state = |tspec: Option<&Value>| -> bool {
            let Some(Value::Object(tm)) = tspec else {
                return false;
            };
            if tm.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.TargetQuery") {
                if let Some(mask) = tm.get("AliveStateMask").and_then(Value::as_str) {
                    if mask.contains("Bit_Dying")
                        || mask.contains("Bit_Deathrattle")
                        || mask.contains("Dead")
                    {
                        return true;
                    }
                }
            }
            tm.get("Alias")
                .and_then(Value::as_str)
                .is_some_and(|a| a.contains("DyingCharacter"))
        };
        let mut candidates = resolve_target_type(self, map.get("TargetType"), ctx);
        if !self.include_limbo && !targets_dying_state(map.get("TargetType")) {
            candidates.retain(|cid| {
                !self.get_entity(cid).is_some_and(|e| {
                    e.current_hp <= 0.0 && !e.is_infinite_hp && e.in_deathrattle_limbo
                })
            });
        }
        let pred = map.get("Predicate");
        let mut matched = Vec::with_capacity(candidates.len());
        for cid in candidates {
            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(cid.clone()));
            ctx.param_entity_stack.push(prev_p1.clone());
            let r = eval_predicate(self, pred, ctx);
            ctx.param_entity_stack.pop();
            ctx.param_entity_id = prev_p1;
            if r? {
                matched.push(cid);
            }
        }
        if let Some(max_num) = map.get("MaxNumber") {
            let cap = self
                .eval_dynamic_value(Some(max_num), ctx, matched.len() as f64)
                .round_ties_even()
                .max(0.0) as usize;
            if map.get("ByRandom").and_then(Value::as_bool).unwrap_or(false)
                && cap > 0
                && !matched.is_empty()
                && map.get("TaskList").is_some_and(Self::json_uses_param_entity)
            {
                let caster_is_enemy = self
                    .get_entity(&ctx.caster_id)
                    .is_some_and(|e| e.is_enemy);
                let enemy_cands: Vec<String> = matched
                    .iter()
                    .filter(|cid| self.get_entity(cid).is_some_and(|e| e.is_enemy))
                    .cloned()
                    .collect();
                let light_cands: Vec<String> = matched
                    .iter()
                    .filter(|cid| self.get_entity(cid).is_some_and(|e| !e.is_enemy))
                    .cloned()
                    .collect();
                let pick_caster = ctx
                    .modifier_owner_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&ctx.caster_id);
                if caster_is_enemy
                    && !light_cands.is_empty()
                    && self.current_turn_entity.as_deref() == Some(ctx.caster_id.as_str())
                    && !self.oracle.enemy_target_plan.is_empty()
                {
                    if !self.oracle.current_enemy_skill_has_damage {
                        matched.clear();
                    } else {
                        let bounce_picked = if cap == 1
                            && light_cands.len() > 1
                            && self.has_enemy_retarget_oracle()
                        {
                            self.pick_enemy_retarget_oracle(pick_caster, &light_cands)
                        } else {
                            None
                        };
                        if let Some(picked) = bounce_picked {
                            if let Some(pos) = matched.iter().position(|x| x == &picked) {
                                if pos > 0 {
                                    let v = matched.remove(pos);
                                    matched.insert(0, v);
                                }
                            }
                        } else {
                        let now_av = self.current_av;
                        let mut picked_order: Vec<String> = Vec::new();
                        for (p_av, p_enemy, subs) in &self.oracle.enemy_target_plan {
                            if (p_av - now_av).abs() < 1.0
                                && (p_enemy.is_empty() || p_enemy == &ctx.caster_id)
                            {
                                if let Some(tlist) = subs
                                    .get(self.oracle.current_enemy_sub_idx)
                                    .or_else(|| subs.first())
                                {
                                    for t in tlist {
                                        if matched.iter().any(|m| m == t)
                                            && !picked_order.iter().any(|p| p == t)
                                        {
                                            picked_order.push(t.clone());
                                        }
                                    }
                                }
                                if !picked_order.is_empty() {
                                    break;
                                }
                            }
                        }
                        if !picked_order.is_empty() {
                            let rest: Vec<String> = matched
                                .into_iter()
                                .filter(|x| !picked_order.contains(x))
                                .collect();
                            matched = picked_order;
                            matched.extend(rest);
                        } else if light_cands.len() > cap {
                            if let Some(picked) = self.pick_ally_retarget_oracle(pick_caster, &light_cands) {
                                if let Some(pos) = matched.iter().position(|x| x == &picked) {
                                    if pos > 0 {
                                        let v = matched.remove(pos);
                                        matched.insert(0, v);
                                    }
                                }
                            }
                        }
                        }
                    }
                } else if matched.len() > cap
                    && enemy_cands.len() > cap
                    && self.has_enemy_retarget_oracle()
                {
                    // An ally passive installed on a teammate acts with the passive
                    // caster's identity (e.g. a marked follow-up attacker), while the
                    // modifier owner is only the teammate whose attack triggered it.
                    // Observed retarget outcomes are keyed by the acting caster.
                    let acting_caster = ctx.caster_id.as_str();
                    let mut picked =
                        self.pick_bound_followup_retarget_oracle(acting_caster, &enemy_cands);
                    if picked.is_none() {
                        picked = self.pick_enemy_retarget_oracle(pick_caster, &enemy_cands);
                    }
                    if picked.is_none() && acting_caster != pick_caster {
                        picked = self.pick_enemy_retarget_oracle(acting_caster, &enemy_cands);
                    }
                    if picked.is_none() {
                        let mut want_mods = Vec::new();
                        if let Some(tl) = map.get("TaskList") {
                            Self::collect_task_modifier_names(tl, &mut want_mods);
                        }
                        if !want_mods.is_empty() {
                            picked = self.pick_mod_add_retarget_oracle(
                                pick_caster,
                                &enemy_cands,
                                &want_mods,
                            );
                        }
                    }
                    if let Some(picked) = picked {
                        if let Some(pos) = matched.iter().position(|x| x == &picked) {
                            if pos > 0 {
                                let v = matched.remove(pos);
                                matched.insert(0, v);
                            }
                        }
                    }
                } else if cap == 1
                    && enemy_cands.len() == 1
                    && self.has_enemy_retarget_oracle()
                {
                    let acting_caster = ctx.caster_id.as_str();
                    let _ = self.pick_bound_followup_retarget_oracle(acting_caster, &enemy_cands);
                } else if enemy_cands.is_empty() && light_cands.len() > cap {
                    let mut picked = self.pick_ally_retarget_oracle(pick_caster, &light_cands);
                    if picked.is_none() && self.has_enemy_retarget_oracle() {
                        let mut want_mods = Vec::new();
                        if let Some(tl) = map.get("TaskList") {
                            Self::collect_task_modifier_names(tl, &mut want_mods);
                        }
                        if !want_mods.is_empty() {
                            picked = self.pick_mod_add_retarget_oracle(
                                pick_caster,
                                &light_cands,
                                &want_mods,
                            );
                        }
                    }
                    if let Some(picked) = picked {
                        if let Some(pos) = matched.iter().position(|x| x == &picked) {
                            if pos > 0 {
                                let v = matched.remove(pos);
                                matched.insert(0, v);
                            }
                        }
                    }
                }
            }
            matched.truncate(cap);
        } else if map.get("ByRandom").and_then(Value::as_bool).unwrap_or(false)
            && matched.len() >= 2
            && !self.oracle.enemy_death_order_oracle.is_empty()
            && map.get("TaskList").is_some_and(Self::json_uses_param_entity)
        {
            let cur_av = self.current_av;
            let mut rank: FxHashMap<&str, usize> = FxHashMap::default();
            for (idx, (d_av, ename)) in self.oracle.enemy_death_order_oracle.iter().enumerate() {
                if (d_av - cur_av).abs() <= 0.10
                    && matched.iter().any(|c| c == ename)
                    && !rank.contains_key(ename.as_str())
                {
                    rank.insert(ename.as_str(), idx);
                }
            }
            if rank.len() >= 2 {
                let fallback = self.oracle.enemy_death_order_oracle.len() + 1;
                let mut indexed: Vec<(usize, usize, String)> = matched
                    .into_iter()
                    .enumerate()
                    .map(|(orig_i, nm)| {
                        let r = rank.get(nm.as_str()).copied().unwrap_or(fallback);
                        (r, orig_i, nm)
                    })
                    .collect();
                indexed.sort_by_key(|(r, orig_i, _)| (*r, *orig_i));
                matched = indexed.into_iter().map(|(_, _, nm)| nm).collect();
            }
        }
        Ok(matched)
    }


}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityId;

    #[test]
    fn test_end_to_end_ability_execution_with_prehit_buff_and_damage() {
        let mut world = BattleWorld::new();
        world.crit_mode = CritMode::Always;

        let mut dps = Entity::new(EntityId(1), "DPS", 134.0, 3000.0, false);
        dps.base_atk = 3000.0;
        dps.base_white_atk = 1200.0;
        dps.base_crit_rate = 1.0;
        dps.base_crit_dmg = 1.50;
        dps.element = "Quantum".to_string();
        dps.energy = 0.0;
        dps.max_energy = 120.0;
        world.add_entity(dps);

        let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 100000.0, true);
        boss.level = 90;
        boss.max_toughness = 120.0;
        boss.current_toughness = 120.0;
        boss.weaknesses = vec!["Quantum".to_string()];
        world.add_entity(boss);

        // Compile an ability that:
        // 1. Checks BP >= 3
        // 2. Consumes 1 BP, adds a modifier with +50% ATK & an OnBeforeHitAll callback that adds +0.30 DMG boost
        // 3. Deals 200% ATK Quantum damage with 30 toughness & 30 energy
        let ab_json = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.PredicateTaskList",
                    "Predicate": {
                        "$type": "RPG.GameCore.ByCompareBP",
                        "CompareType": "GreaterEqual",
                        "CompareValue": {"FixedValue": {"Value": 3}}
                    },
                    "SuccessTaskList": [
                        {
                            "$type": "RPG.GameCore.ModifyTeamBoostPoint",
                            "AddValue": {"FixedValue": {"Value": -1}}
                        },
                        {
                            "$type": "RPG.GameCore.AddModifier",
                            "TargetType": {"Alias": "Caster"},
                            "ModifierName": "M_SkillBuff"
                        },
                        {
                            "$type": "RPG.GameCore.DamageByAttackProperty",
                            "TargetType": {"Alias": "AbilityTargetEntity"},
                            "AttackProperty": {
                                "DamageType": "Quantum",
                                "DamageProperty": "Attack",
                                "DamagePercentage": {"FixedValue": {"Value": 2.0}},
                                "StanceValue": {"FixedValue": {"Value": 30.0}},
                                "SPHitRatio": {"FixedValue": {"Value": 1.0}}
                            }
                        }
                    ]
                }
            ],
            "Modifiers": {
                "M_SkillBuff": {
                    "Stacking": "Replace",
                    "LifeTime": {"FixedValue": {"Value": 2}},
                    "Properties": {
                        "AttackAddedRatio": {"FixedValue": {"Value": 0.50}}
                    },
                    "_CallbackList": [
                        {
                            "Event": "OnBeforeHitAll",
                            "Priority": -80,
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.ModifyDamageData",
                                    "Property": "AllDamageTypeAddedRatio",
                                    "Value": {"FixedValue": {"Value": 0.30}}
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        world.bundle_mut().load_ability_json("Ab_Skill", ab_json).unwrap();
        world.active_skill_sp_base = Some(30.0);
        let mut ctx = ExecutionContext::new("DPS", "Ab_Skill");
        ctx.ability_target_ids = vec!["Boss".to_string()];
        ctx.current_skill_type = "Skill".to_string();

        world.execute_ability("Ab_Skill", ctx, "OnStart").unwrap();

        // SP consumed 3 -> 2
        assert_eq!(world.sp.current_sp, 2);
        // ATK = 3000 + 1200 * 0.50 = 3600; base_dmg = 7200; crit = 2.5; dmg_boost = 1.3;
        // def_mult = 1000 / (1000 + 1100) = 10/21; res_mult = 1.0 (Quantum weak); toughness = 0.9
        assert_eq!(world.damage_log.len(), 1);
        let rec = &world.damage_log[0];
        let expected = 7200.0 * 2.5 * 1.3 * (1000.0 / 2100.0) * 1.0 * 1.0 * 0.9;
        assert!((rec.breakdown.final_damage - expected).abs() < 1e-6);
        assert!((world.get_entity("Boss").unwrap().current_toughness - 90.0).abs() < 1e-6);
        assert!((world.get_entity("DPS").unwrap().energy - 30.0).abs() < 1e-6);
    }

    #[test]
    fn test_phase3_templates_predicates_hp_lock_dispel_and_v2_obfuscated_ops() {
        let mut world = BattleWorld::new();
        world.crit_mode = CritMode::Always;
        world.stage_type = "Peak".to_string();
        world.elation_points = 5.0;
        *world.invasion_monster_params = vec![1.5, 2.5];

        let mut hero = Entity::new(EntityId(1), "Hero", 140.0, 5000.0, false);
        hero.avatar_id = 1409;
        hero.avatar_base_type = "Memory".to_string();
        hero.base_crit_rate = 1.0;
        hero.base_crit_dmg = 1.0;
        hero.element = "Wind".to_string();
        hero.custom_value_tag_hashes.insert(dotnet_hash("Tag_Ready"));
        world.add_entity(hero);

        let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 10000.0, true);
        boss.monster_id = 501402404;
        boss.monster_rank = "BigBoss".to_string();
        boss.monster_phase = 2;
        boss.max_phase = 3;
        boss.level = 90;
        boss.damage_res.insert("Wind".to_string(), 0.20);
        world.add_entity(boss);

        world
            .invasion_target_cache
            .borrow_mut()
            .insert("Boss".to_string(), true);

        let ab_json = r#"{
            "TargetInfo": {"TargetType": "SkillTargetEntityList"},
            "TaskListTemplate": [
                {
                    "Name": "Tpl_Test",
                    "TaskList": [
                        {
                            "$type": "RPG.GameCore.LockTargetHP",
                            "TargetType": {"Alias": "AbilityTargetEntity"},
                            "LockKey": "phase_lock",
                            "Threshold": {"FixedValue": {"Value": 5000.0}}
                        },
                        {
                            "$type": "RPG.GameCore.DamageByAttackProperty",
                            "TargetType": {"Alias": "AbilityTargetEntity"},
                            "AttackProperty": {
                                "DamageType": {"DamageType": "Wind"},
                                "FormulaType": "ByMaxHP",
                                "DamagePercentage": {"FixedValue": {"Value": 10.0}}
                            }
                        },
                        {
                            "$type": "RPG.GameCore.TaskTemplateFetchParamSequence",
                            "ParamName": "AfterHit"
                        }
                    ]
                }
            ],
            "OnStart": [
                {
                    "$type": "JDOLDFECMPL",
                    "AJHHCOHFIFA": {"FixedValue": {"Value": 3.0}},
                    "FKCKKFALPBK": "ADD"
                },
                {
                    "$type": "DIHCJLDIMNA",
                    "FHLJGDGMMHK": "ElationSnap"
                },
                {
                    "$type": "IJJGPIPMNAE",
                    "DKJFDABPLCO": {"FixedValue": {"Value": 1}},
                    "FHLJGDGMMHK": "InvParam1",
                    "OLPAJJAEEHH": {"Alias": "Caster"}
                },
                {
                    "$type": "RPG.GameCore.PredicateTaskList",
                    "Predicate": {
                        "$type": "RPG.GameCore.ByAnd",
                        "PredicateList": [
                            {"$type": "RPG.GameCore.ByCompareStageType", "StageType": "Peak"},
                            {"$type": "RPG.GameCore.ByAvatarBaseType", "TargetType": {"Alias": "Caster"}, "AvatarBaseType": "Memory"},
                            {"$type": "RPG.GameCore.ByCompareMonsterRank", "TargetType": {"Alias": "AbilityTargetEntity"}, "Rank": "BigBoss"},
                            {"$type": "RPG.GameCore.ByCompareMonsterPhase", "TargetType": {"Alias": "AbilityTargetEntity"}, "CompareType": "Equal", "CompareValue": {"FixedValue": {"Value": 2}}},
                            {"$type": "RPG.GameCore.ByCheckCustomValueBool", "TargetType": {"Alias": "Caster"}, "Key": "Tag_Ready"},
                            {"$type": "DNILHDGHLGL", "TargetType": {"Alias": "AbilityTargetEntity"}}
                        ]
                    },
                    "SuccessTaskList": [
                        {
                            "$type": "RPG.GameCore.IncludeTaskListTemplate",
                            "Name": "Tpl_Test",
                            "TemplateParamSequences": {
                                "AfterHit": [
                                    {
                                        "$type": "RPG.GameCore.TurnInsertAbility",
                                        "AbilityName": {"Value": "Ab_FollowUp"},
                                        "InsertAbilityPriority": "Character_ChainSkill"
                                    }
                                ]
                            }
                        }
                    ]
                }
            ]
        }"#;

        world.bundle_mut().load_ability_json("Ab_P3", ab_json).unwrap();
        let mut ctx = ExecutionContext::new("Hero", "Ab_P3");
        ctx.skill_target_ids = vec!["Boss".to_string()];
        ctx.ability_target_ids = vec!["Boss".to_string()];
        world.execute_ability("Ab_P3", ctx, "OnStart").unwrap();

        // Elation points 5 + 3 = 8, captured into ElationSnap; invasion param[1] = 2.5
        assert!((world.elation_points - 8.0).abs() < 1e-6);
        assert!((world.entity_dynamics[&("Hero".to_string(), dotnet_hash("ElationSnap"))] - 8.0).abs() < 1e-6);
        assert!((world.entity_dynamics[&("Hero".to_string(), dotnet_hash("InvParam1"))] - 2.5).abs() < 1e-6);
        // HP locked at 5000 even after massive ByMaxHP hit
        assert_eq!(world.damage_log.len(), 1);
        assert!((world.get_entity("Boss").unwrap().current_hp - 5000.0).abs() < 1e-6);
        // TurnInsertAbility queued via TaskTemplateFetchParamSequence
        assert_eq!(world.scheduler.staging_intents.len(), 1);
        assert_eq!(world.scheduler.staging_intents[0].name, "Ab_FollowUp");

        // FBCGHKLKHJN Disable clears HP lock
        let unlock = serde_json::json!({
            "$type": "FBCGHKLKHJN",
            "MEPFOEEGBEA": "Disable",
            "TargetType": {"Alias": "AbilityTargetEntity"}
        });
        let mut uctx = ExecutionContext::new("Hero", "Ab_P3");
        uctx.ability_target_ids = vec!["Boss".to_string()];
        world.execute_task(&unlock, &mut uctx).unwrap();
        assert!(world.get_entity("Boss").unwrap().locked_hp_thresholds.is_empty());
    }

    #[test]
    fn test_phase3b_switch_case_schema_attack_grouping_and_summon_monster() {
        let mut world = BattleWorld::new();
        world.crit_mode = CritMode::Always;

        let mut hero = Entity::new(EntityId(1), "Hero", 134.0, 4000.0, false);
        hero.base_atk = 1000.0;
        hero.base_crit_rate = 1.0;
        hero.base_crit_dmg = 1.0;
        hero.element = "Ice".to_string();
        world.add_entity(hero);

        let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 100000.0, true);
        boss.level = 80;
        boss.is_boss = true;
        boss.weaknesses = vec!["Ice".to_string()];
        world.add_entity(boss);

        // Register a summon blueprint (monster_id=9001)
        world.summon_blueprints.insert(
            9001,
            SummonMonsterBlueprint {
                monster_id: 9001,
                monster_template_id: 90010,
                name: "Minion".to_string(),
                rank: "Minion".to_string(),
                level: 80,
                max_hp: 5000.0,
                base_atk: 500.0,
                base_def: 500.0,
                base_speed: 110.0,
                max_toughness: 30.0,
                initial_distance: 10000.0,
                initial_delay_ratio: 1.0,
                is_boss: false,
                weaknesses: vec!["Ice".to_string()],
                damage_res: FxHashMap::default(),
                effect_res: 0.1,
                ability_list: Vec::new(),
                passive_start_abilities: Vec::new(),
                initial_dynamics: FxHashMap::default(),
                custom_value_tag_hashes: FxHashSet::default(),
                ai_spec_json: None,
                max_phase: 1,
                phase_max_hps: Vec::new(),
                phase_max_toughnesses: Vec::new(),
                stance_count: 1,
                summon_ids: Vec::new(),
            },
        );

        let ab_json = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.AddModifier",
                    "TargetType": {"Alias": "Caster"},
                    "ModifierName": "M_Hooks"
                },
                {
                    "$type": "RPG.GameCore.LoopExecuteTaskList",
                    "MaxLoopCount": {"FixedValue": {"Value": 3}},
                    "TaskList": [
                        {
                            "$type": "RPG.GameCore.DamageByAttackProperty",
                            "TargetType": {"Alias": "AbilityTargetEntity"},
                            "AttackProperty": {
                                "DamageType": "Ice",
                                "DamageProperty": "Attack",
                                "DamagePercentage": {"FixedValue": {"Value": 1.0}}
                            }
                        }
                    ]
                }
            ],
            "Modifiers": {
                "M_Hooks": {
                    "Stacking": "Unique",
                    "_CallbackList": [
                        {
                            "Event": "OnAttackerPrepareAttackData",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": {"Hash": 101},
                                    "AddValue": {"FixedValue": {"Value": 1.0}}
                                }
                            ]
                        },
                        {
                            "Event": "OnAfterAttack",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                    "TargetType": {"Alias": "Caster"},
                                    "DynamicKey": {"Hash": 102},
                                    "AddValue": {"FixedValue": {"Value": 1.0}}
                                }
                            ]
                        },
                        {
                            "Event": "OnListenBeforeHitAll",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByCharacterCount",
                                    "TargetType": {"Alias": "Caster"},
                                    "ReadTargetType": {"Alias": "AllDarkTeam"},
                                    "AliveOnly": true,
                                    "DynamicKey": {"Hash": 103}
                                },
                                {
                                    "$type": "RPG.GameCore.SwitchCaseByDynamicValue",
                                    "Switch": {"IsDynamic": true, "DynamicKey": {"Hash": 103}},
                                    "CompareType": "Equal",
                                    "CaseTaskList": [
                                        {
                                            "Case": {"FixedValue": {"Value": 1}},
                                            "TaskList": [
                                                {
                                                    "$type": "RPG.GameCore.ModifyDamageData",
                                                    "Attacker_BaseDamageMultiRatio": {"FixedValue": {"Value": 1.5}}
                                                }
                                            ]
                                        },
                                        {
                                            "Case": {"FixedValue": {"Value": 3}},
                                            "TaskList": [
                                                {
                                                    "$type": "RPG.GameCore.ModifyDamageData",
                                                    "Attacker_BaseDamageMultiRatio": {"FixedValue": {"Value": 1.25}}
                                                }
                                            ]
                                        }
                                    ]
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        world.bundle_mut().load_ability_json("Ab_3b", ab_json).unwrap();
        let mut ctx = ExecutionContext::new("Hero", "Ab_3b");
        ctx.ability_target_ids = vec!["Boss".to_string()];
        world.execute_ability("Ab_3b", ctx, "OnStart").unwrap();

        // 3 hits fired, but PrepareAttackData & AfterAttack each fired ONCE
        assert_eq!(world.damage_log.len(), 3);
        assert!((world.entity_dynamics[&("Hero".to_string(), 101)] - 1.0).abs() < 1e-6);
        assert!((world.entity_dynamics[&("Hero".to_string(), 102)] - 1.0).abs() < 1e-6);
        // 1 enemy -> 1.5x BaseDamageMultiRatio -> base_dmg = 1500
        assert!((world.damage_log[0].breakdown.base_dmg - 1500.0).abs() < 1e-6);

        // Summon 2 minions via KeepOnEdge -> alive enemies become 3 ([Minion_2, Boss, Minion_1])
        let summon_task = serde_json::json!({
            "$type": "RPG.GameCore.SummonMonster",
            "SummonMonsterDataList": [
                {"MonsterID": {"FixedValue": {"Value": 9001}}, "LocationType": "KeepOnEdge"},
                {"MonsterID": {"FixedValue": {"Value": 9001}}, "LocationType": "KeepOnEdge"}
            ]
        });
        let mut sctx = ExecutionContext::new("Boss", "Ab_Summon");
        world.execute_task(&summon_task, &mut sctx).unwrap();
        let enemy_names: Vec<&str> = world
            .entities
            .iter()
            .filter(|e| e.is_enemy)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(enemy_names, vec!["Minion_2", "Boss", "Minion_1"]);
        assert_eq!(
            world.named_targets_map.get("LastSummonMonsters").unwrap(),
            &vec!["Minion_1".to_string(), "Minion_2".to_string()]
        );

        // Re-cast Ab_3b with 3 enemies -> 1.25x BaseDamageMultiRatio -> base_dmg = 1250
        let mut ctx2 = ExecutionContext::new("Hero", "Ab_3b");
        ctx2.ability_target_ids = vec!["Boss".to_string()];
        world.execute_ability("Ab_3b", ctx2, "OnStart").unwrap();
        assert_eq!(world.damage_log.len(), 6);
        assert!((world.damage_log[3].breakdown.base_dmg - 1250.0).abs() < 1e-6);
    }

    #[test]
    fn test_set_die_immediately_only_finalizes_limbo_when_enabled() {
        let mut world = BattleWorld::new();
        let servant = Entity::new(EntityId(1), "Servant", 134.0, 4000.0, false);
        world.add_entity(servant);

        // Enable: false on an alive entity must not kill it
        let task_disable = serde_json::json!({
            "$type": "RPG.GameCore.SetDieImmediately",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "Enable": false
        });
        let mut ctx = ExecutionContext::new("Servant", "Passive");
        world.execute_task(&task_disable, &mut ctx).unwrap();
        assert!((world.get_entity("Servant").unwrap().current_hp - 4000.0).abs() < 1e-6);

        // Enable: true on an alive entity NOT in deathrattle limbo must not kill it
        let task_enable = serde_json::json!({
            "$type": "RPG.GameCore.SetDieImmediately",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "Enable": true
        });
        world.execute_task(&task_enable, &mut ctx).unwrap();
        assert!((world.get_entity("Servant").unwrap().current_hp - 4000.0).abs() < 1e-6);

        // Enable: true on an entity in deathrattle limbo finalizes its death
        world.get_entity_mut("Servant").unwrap().in_deathrattle_limbo = true;
        world.execute_task(&task_enable, &mut ctx).unwrap();
        let s = world.get_entity("Servant").unwrap();
        assert_eq!(s.current_hp, 0.0);
        assert!(!s.in_deathrattle_limbo);
    }

    #[test]
    fn test_sync_entity_hp_after_max_hp_change() {
        let mut world = BattleWorld::new();
        let mut hero = Entity::new(EntityId(1), "Hero", 100.0, 2000.0, false);
        hero.base_white_hp = 1000.0;
        hero.current_hp = 1000.0; // 50% HP
        world.add_entity(hero);

        let ab_json = serde_json::json!({
            "Name": "Ab_MaxHpBuff",
            "Modifiers": {
                "M_HpUp": {
                    "ModifierName": "M_HpUp",
                    "Properties": {
                        "HPAddedRatio": {"FixedValue": {"Value": 0.5}}
                    }
                }
            }
        });
        world
            .bundle_mut()
            .load_ability_json("Ab_MaxHpBuff", &ab_json.to_string())
            .unwrap();

        let ctx = ExecutionContext::new("Hero", "Ab_MaxHpBuff");
        let uid = world
            .add_modifier_with_lifecycle(
                "Hero",
                "M_HpUp",
                "",
                None,
                None,
                None,
                false,
                None,
                false,
                FxHashMap::default(),
                FxHashMap::default(),
                &ctx,
            )
            .unwrap()
            .unwrap();
        // MaxHP: 2000 -> 2500 (+500 from 1000 * 0.5), HP scales 1000 -> 1250
        let new_max = world.calculate_entity_stat("Hero", StatType::MaxHpPercent, false, None);
        assert!((new_max - 2500.0).abs() < 1e-6);
        assert!((world.get_entity("Hero").unwrap().current_hp - 1250.0).abs() < 1e-6);

        // Removing the buff scales HP back 1250 -> 1000
        world.destroy_modifier_with_lifecycle(uid).unwrap();
        let restored_max = world.calculate_entity_stat("Hero", StatType::MaxHpPercent, false, None);
        assert!((restored_max - 2000.0).abs() < 1e-6);
        assert!((world.get_entity("Hero").unwrap().current_hp - 1000.0).abs() < 1e-6);
    }

    #[test]
    fn test_create_servant_attaches_existing_halos_and_scales_white_hp() {
        let mut world = BattleWorld::new();
        let mut master = Entity::new(EntityId(1), "Master", 100.0, 4000.0, false);
        master.base_white_hp = 2000.0;
        world.add_entity(master);

        let ab_json = serde_json::json!({
            "Name": "Ab_Halo",
            "Modifiers": {
                "M_HaloHolder": {
                    "ModifierName": "M_HaloHolder",
                    "AdditionConfig": {
                        "SubModifierList": [
                            {
                                "Name": "M_TeamHpHalo",
                                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllTeamMember"},
                                "IsHaloStatus": true
                            }
                        ]
                    }
                },
                "M_TeamHpHalo": {
                    "ModifierName": "M_TeamHpHalo",
                    "Properties": {
                        "HPAddedRatio": {"FixedValue": {"Value": 0.2}}
                    }
                }
            }
        });
        world
            .bundle_mut()
            .load_ability_json("Ab_Halo", &ab_json.to_string())
            .unwrap();

        let ctx = ExecutionContext::new("Master", "Ab_Halo");
        world
            .add_modifier_with_lifecycle(
                "Master",
                "M_HaloHolder",
                "",
                None,
                None,
                None,
                false,
                None,
                false,
                FxHashMap::default(),
                FxHashMap::default(),
                &ctx,
            )
            .unwrap();

        world.servant_blueprints.insert(
            11413,
            ServantBlueprint {
                servant_id: 11413,
                name: "Memo".to_string(),
                hp_inherit: 0.5,
                hp_base: 300.0,
                speed_inherit: 0.0,
                speed_base: 160.0,
                ability_list: Vec::new(),
                passive_start_abilities: Vec::new(),
                initial_dynamics: FxHashMap::default(),
                basic_ability: String::new(),
                skill_ability: String::new(),
                skill_abilities_by_key: FxHashMap::default(),
                skill_sp_bases: FxHashMap::default(),
                skill_ids_by_key: FxHashMap::default(),
                skill_target_infos: FxHashMap::default(),
                is_player_controlled: false,
            },
        );

        let summon_task = serde_json::json!({
            "$type": "RPG.GameCore.CreateServant",
            "ServantID": {"FixedValue": {"Value": 11413}}
        });
        let mut sctx = ExecutionContext::new("Master", "Ab_Summon");
        world.execute_task(&summon_task, &mut sctx).unwrap();

        let (memo_white_hp, memo_cur_hp) = {
            let memo = world.get_entity("Memo").unwrap();
            (memo.base_white_hp, memo.current_hp)
        };
        // base_white_hp = 2000 * 0.5 = 1000 (no + hp_base)
        assert!((memo_white_hp - 1000.0).abs() < 1e-6);
        // base_max_hp = 4000 * 0.5 + 300 = 2300; halo adds 1000 * 0.2 = 200 -> 2500
        let memo_max = world.calculate_entity_stat("Memo", StatType::MaxHpPercent, false, None);
        assert!((memo_max - 2500.0).abs() < 1e-6);
        assert!((memo_cur_hp - 2500.0).abs() < 1e-6);
    }

    #[test]
    fn test_retarget_filters_deathrattle_limbo_unless_targeting_dying_state() {
        let mut world = BattleWorld::new();
        let ally = Entity::new(EntityId(1), "Ally", 100.0, 4000.0, false);
        world.add_entity(ally);
        let mut enemy_limbo = Entity::new(EntityId(2), "EnemyLimbo", 100.0, 1000.0, true);
        enemy_limbo.current_hp = 0.0;
        enemy_limbo.in_deathrattle_limbo = true;
        world.add_entity(enemy_limbo);

        let retarget_normal = serde_json::json!({
            "$type": "RPG.GameCore.Retarget",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
            "TaskList": [{
                "$type": "RPG.GameCore.SetDynamicValue",
                "TargetType": "Caster",
                "Key": "NormalMatched",
                "Value": {"FixedValue": {"Value": 1.0}}
            }],
            "FailedTaskList": [{
                "$type": "RPG.GameCore.SetDynamicValue",
                "TargetType": "Caster",
                "Key": "NormalFailed",
                "Value": {"FixedValue": {"Value": 1.0}}
            }]
        });
        let mut ctx = ExecutionContext::new("Ally", "Ab_Test");
        world.execute_task(&retarget_normal, &mut ctx).unwrap();
        assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("NormalMatched"), &ctx), 0.0);
        assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("NormalFailed"), &ctx), 1.0);

        let retarget_dying_alias = serde_json::json!({
            "$type": "RPG.GameCore.Retarget",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeamDyingCharacter"},
            "TaskList": [{
                "$type": "RPG.GameCore.SetDynamicValue",
                "TargetType": "Caster",
                "Key": "DyingAliasMatched",
                "Value": {"FixedValue": {"Value": 1.0}}
            }]
        });
        world.execute_task(&retarget_dying_alias, &mut ctx).unwrap();
        assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("DyingAliasMatched"), &ctx), 1.0);

        let retarget_query = serde_json::json!({
            "$type": "RPG.GameCore.Retarget",
            "TargetType": {
                "$type": "RPG.GameCore.TargetQuery",
                "Team": "Dark",
                "AliveStateMask": "Bit_Deathrattle"
            },
            "TaskList": [{
                "$type": "RPG.GameCore.SetDynamicValue",
                "TargetType": "Caster",
                "Key": "QueryMatched",
                "Value": {"FixedValue": {"Value": 1.0}}
            }]
        });
        world.execute_task(&retarget_query, &mut ctx).unwrap();
        assert_eq!(world.get_dynamic_value("Ally", dotnet_hash("QueryMatched"), &ctx), 1.0);
    }

    #[test]
    fn test_destroy_battle_character_clears_added_abilities_for_recreate() {
        let mut world = BattleWorld::new();
        let enemy = Entity::new(EntityId(1), "Enemy", 100.0, 1000.0, true);
        world.add_entity(enemy);

        let be_ab_json = serde_json::json!({
            "Name": "Ab_BE_Check",
            "Modifiers": {
                "M_BE_Check": {
                    "_CallbackList": []
                }
            },
            "OnAdd": [{
                "$type": "RPG.GameCore.AddModifier",
                "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                "ModifierName": {"Value": "M_BE_Check"}
            }]
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_BE_Check", &be_ab_json.to_string())
            .unwrap();
        world.battle_event_blueprints.insert(
            99901,
            BattleEventBlueprint {
                event_id: 99901,
                event_sub_type: String::new(),
                team: "TeamDark".to_string(),
                level: 80,
                base_speed: 100.0,
                base_atk: 100.0,
                max_hp: 1000.0,
                max_sp: 0.0,
                element: String::new(),
                have_action_delay: true,
                ability_list: vec!["Ab_BE_Check".to_string()],
                passive_start_abilities: Vec::new(),
                initial_dynamics: FxHashMap::default(),
                skills: FxHashMap::default(),
                default_skill_key: "Skill01".to_string(),
                elation_skills: Vec::new(),
                skill_list: Vec::new(),
                skill_tags: FxHashMap::default(),
            },
        );

        let create_task = serde_json::json!({
            "$type": "RPG.GameCore.CreateBattleEvent",
            "EventID": {"FixedValue": {"Value": 99901}},
            "Team": "TeamDark"
        });
        let destroy_task = serde_json::json!({
            "$type": "RPG.GameCore.DestroyBattleCharacter",
            "CharacterUniqueName": "BE_Unique"
        });
        let mut ctx = ExecutionContext::new("Enemy", "Ab_Spawner");

        // First create: OnAdd attaches M_BE_Check.
        world.execute_task(&create_task, &mut ctx).unwrap();
        assert!(world.modifier_engine.has_modifier("BattleEvent_99901", "M_BE_Check", None));
        world.named_targets_map.insert("BE_Unique".to_string(), vec!["BattleEvent_99901".to_string()]);

        // Destroy via DestroyBattleCharacter: must clear modifiers and added_abilities.
        world.execute_task(&destroy_task, &mut ctx).unwrap();
        assert!(!world.modifier_engine.has_modifier("BattleEvent_99901", "M_BE_Check", None));
        assert!(!world.added_abilities.contains(&("BattleEvent_99901".to_string(), "Ab_BE_Check".to_string())));

        // Re-create: OnAdd must run again and re-attach M_BE_Check.
        world.execute_task(&create_task, &mut ctx).unwrap();
        assert!(world.modifier_engine.has_modifier("BattleEvent_99901", "M_BE_Check", None));
    }

    #[test]
    fn summon_monster_inherits_phase_hp_and_toughness_for_set_monster_phase() {
        let mut world = BattleWorld::new();
        let boss = Entity::new(EntityId(1), "Boss", 120.0, 10000.0, true);
        world.add_entity(boss);
        let ab_json = serde_json::json!({
            "Name": "Ab_SummonPhase3",
            "OnStart": [
                {
                    "$type": "RPG.GameCore.SetMonsterPhase",
                    "PhaseNum": 3
                }
            ]
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_SummonPhase3", &ab_json.to_string())
            .unwrap();
        world.summon_blueprints.insert(
            9050,
            SummonMonsterBlueprint {
                monster_id: 9050,
                monster_template_id: 90500,
                name: "BossAvatar".to_string(),
                rank: "BigBoss".to_string(),
                level: 100,
                max_hp: 10000.0,
                base_atk: 700.0,
                base_def: 1200.0,
                base_speed: 140.0,
                max_toughness: 1200.0,
                initial_distance: 10000.0,
                initial_delay_ratio: 1.0,
                is_boss: true,
                weaknesses: vec!["Fire".to_string()],
                damage_res: FxHashMap::default(),
                effect_res: 0.3,
                ability_list: vec!["Ab_SummonPhase3".to_string()],
                passive_start_abilities: vec!["Ab_SummonPhase3".to_string()],
                initial_dynamics: FxHashMap::default(),
                custom_value_tag_hashes: FxHashSet::default(),
                ai_spec_json: None,
                max_phase: 3,
                phase_max_hps: vec![10000.0, 12000.0, 16500.0],
                phase_max_toughnesses: vec![1200.0, 1320.0, 2040.0],
                stance_count: 1,
                summon_ids: Vec::new(),
            },
        );

        let summon_task = serde_json::json!({
            "$type": "RPG.GameCore.SummonMonster",
            "SummonMonsterDataList": [
                {
                    "MonsterID": {"FixedValue": {"Value": 9050}}
                }
            ]
        });
        let mut ctx = ExecutionContext::new("Boss", "Ab_PhaseTransition");
        world.execute_task(&summon_task, &mut ctx).unwrap();

        let summoned = world
            .get_entity("BossAvatar_1")
            .expect("summoned boss avatar should exist");
        assert_eq!(summoned.monster_phase, 3);
        assert_eq!(summoned.max_phase, 3);
        assert!((summoned.base_max_hp - 16500.0).abs() < 1e-6);
        assert!((summoned.current_hp - 16500.0).abs() < 1e-6);
        assert!((summoned.max_toughness - 2040.0).abs() < 1e-6);
        assert!((summoned.current_toughness - 2040.0).abs() < 1e-6);
    }

    #[test]
    fn damage_by_attack_property_is_nonlethal_clamps_to_one_hp() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Boss", 120.0, 10000.0, true));
        let mut add = Entity::new(EntityId(2), "Minion", 100.0, 500.0, true);
        add.current_hp = 200.0;
        world.add_entity(add);

        let dmg_task = serde_json::json!({
            "$type": "RPG.GameCore.DamageByAttackProperty",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
            "AttackProperty": {
                "$type": "RPG.GameCore.AttackData",
                "DamageType": {"DamageType": "Fire"},
                "FormulaType": "ByMaxHP",
                "DamagePercentage": {"IsDynamic": false, "FixedValue": {"Value": 0.05}},
                "AttackType": "Pursued",
                "FinalFormulaType": "ByBaseDamage",
                "IsNonlethal": true
            }
        });
        let mut ctx = ExecutionContext::new("Boss", "Ab_Nonlethal");
        world.execute_task(&dmg_task, &mut ctx).unwrap();

        let minion = world.get_entity("Minion").expect("minion should exist");
        assert!((minion.current_hp - 1.0).abs() < 1e-6);
        assert!(world.pending_dying_entities.is_empty());

        let boss = world.get_entity("Boss").expect("boss should exist");
        assert!((boss.current_hp - 9500.0).abs() < 1e-6);
    }

    #[test]
    fn damage_by_attack_property_is_nonlethal_does_not_trigger_one_hp_lock() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Boss", 120.0, 10000.0, true));
        let mut add = Entity::new(EntityId(2), "Minion", 100.0, 500.0, true);
        add.current_hp = 200.0;
        add.locked_hp_thresholds.insert("LockOneHP".to_string(), 1.0);
        world.add_entity(add);

        let ab_json = serde_json::json!({
            "Name": "Ab_Nonlethal",
            "Modifiers": {
                "M_LockWatcher": {
                    "_CallbackList": [
                        {
                            "Event": "OnLockHPThresholdReached",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.AddModifier",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                    "ModifierName": {"Value": "M_LockReachedMark"}
                                }
                            ]
                        }
                    ]
                },
                "M_LockReachedMark": {}
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_Nonlethal", &ab_json.to_string())
            .unwrap();
        let mut setup_ctx = ExecutionContext::new("Boss", "Ab_Nonlethal");
        let add_mod = serde_json::json!({
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
            "ModifierName": {"Value": "M_LockWatcher"}
        });
        world.execute_task(&add_mod, &mut setup_ctx).unwrap();

        let nonlethal_dmg = serde_json::json!({
            "$type": "RPG.GameCore.DamageByAttackProperty",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
            "AttackProperty": {
                "$type": "RPG.GameCore.AttackData",
                "DamageType": {"DamageType": "Fire"},
                "FormulaType": "ByMaxHP",
                "DamagePercentage": {"IsDynamic": false, "FixedValue": {"Value": 0.05}},
                "AttackType": "Pursued",
                "FinalFormulaType": "ByBaseDamage",
                "IsNonlethal": true
            }
        });
        let mut ctx = ExecutionContext::new("Boss", "Ab_Nonlethal");
        world.execute_task(&nonlethal_dmg, &mut ctx).unwrap();

        let minion = world.get_entity("Minion").expect("minion should exist");
        assert!((minion.current_hp - 1.0).abs() < 1e-6);
        assert!(!world.modifier_engine.has_modifier("Minion", "M_LockReachedMark", None));

        let lethal_dmg = serde_json::json!({
            "$type": "RPG.GameCore.DamageByAttackProperty",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllDarkTeam"},
            "AttackProperty": {
                "$type": "RPG.GameCore.AttackData",
                "DamageType": {"DamageType": "Fire"},
                "FormulaType": "ByMaxHP",
                "DamagePercentage": {"IsDynamic": false, "FixedValue": {"Value": 0.05}},
                "AttackType": "Pursued",
                "FinalFormulaType": "ByBaseDamage"
            }
        });
        world.execute_task(&lethal_dmg, &mut ctx).unwrap();

        let minion = world.get_entity("Minion").expect("minion should exist");
        assert!((minion.current_hp - 1.0).abs() < 1e-6);
        assert!(world.modifier_engine.has_modifier("Minion", "M_LockReachedMark", None));
    }

    #[test]
    fn test_set_dynamic_value_by_delay_cumulate_uses_global_elapsed_av() {
        let mut world = BattleWorld::new();
        world.current_av = 182.5;
        let mut hero = Entity::new(EntityId(1), "Hero", 100.0, 1000.0, false);
        hero.distance_remaining = 4321.0;
        world.add_entity(hero);

        let task = serde_json::json!({
            "$type": "RPG.GameCore.SetDynamicValueByDelayCumulate",
            "DynamicKey": "DelayVal"
        });
        let h_delay = dotnet_hash("DelayVal");

        let mut hero_ctx = ExecutionContext::new("Hero", "");
        world.execute_task(&task, &mut hero_ctx).unwrap();
        let hero_val = world
            .entity_dynamics
            .get(&("Hero".to_string(), h_delay))
            .copied()
            .unwrap_or(-1.0);
        assert!(
            (hero_val - 182.5).abs() < 1e-6,
            "expected global elapsed AV 182.5, got {hero_val}"
        );

        let mut level_ctx = ExecutionContext::new("__LEVEL__", "");
        world.execute_task(&task, &mut level_ctx).unwrap();
        let level_val = world
            .entity_dynamics
            .get(&("__LEVEL__".to_string(), h_delay))
            .copied()
            .unwrap_or(-1.0);
        assert!(
            (level_val - 182.5).abs() < 1e-6,
            "expected global elapsed AV 182.5 on __LEVEL__, got {level_val}"
        );
    }

    #[test]
    fn test_set_dynamic_value_by_current_bp_handles_dirty_value_type() {
        let mut world = BattleWorld::new();
        world.sp.max_sp = 9;
        world.sp.current_sp = 7;
        world.add_entity(Entity::new(EntityId(1), "Hero", 100.0, 1000.0, false));

        let mut ctx = ExecutionContext::new("Hero", "");
        let task_normal = serde_json::json!({
            "$type": "RPG.GameCore.SetDynamicValueByCurrentBP",
            "DynamicKey": "CurBP"
        });
        let task_dirty = serde_json::json!({
            "$type": "RPG.GameCore.SetDynamicValueByCurrentBP",
            "DynamicKey": "DirtyBP",
            "ValueType": "Dirty"
        });
        world.execute_task(&task_normal, &mut ctx).unwrap();
        world.execute_task(&task_dirty, &mut ctx).unwrap();

        let h_cur = dotnet_hash("CurBP");
        let h_dirty = dotnet_hash("DirtyBP");
        let cur_val = world
            .entity_dynamics
            .get(&("Hero".to_string(), h_cur))
            .copied()
            .unwrap_or(-1.0);
        let dirty_val = world
            .entity_dynamics
            .get(&("Hero".to_string(), h_dirty))
            .copied()
            .unwrap_or(-1.0);
        assert!((cur_val - 7.0).abs() < 1e-6, "expected CurBP=7.0, got {cur_val}");
        assert!(
            (dirty_val - 0.0).abs() < 1e-6,
            "expected DirtyBP=0.0, got {dirty_val}"
        );
    }

    #[test]
    fn test_same_av_cross_ally_bp_listener_buff_expires_on_owner_turn_end() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "AllyA", 100.0, 1000.0, false));
        world.add_entity(Entity::new(EntityId(2), "AllyB", 100.0, 1000.0, false));

        let ab_json = serde_json::json!({
            "Name": "Ab_BpListenerCounterexample",
            "Modifiers": {
                "M_BpWatcher": {
                    "_CallbackList": [
                        {
                            "Event": "OnListenBpChange",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.AddModifier",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                    "ModifierName": {"Value": "M_OneTurnBuff"},
                                    "LifeTime": {"IsDynamic": false, "FixedValue": {"Value": 1}}
                                }
                            ]
                        }
                    ]
                },
                "M_OneTurnBuff": {
                    "Stacking": "ReplaceByCaster",
                    "LifeStepMoment": "TurnEnd"
                }
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_BpListenerCounterexample", &ab_json.to_string())
            .unwrap();

        let mut setup_ctx = ExecutionContext::new("AllyB", "Ab_BpListenerCounterexample");
        let add_watcher = serde_json::json!({
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "ModifierName": {"Value": "M_BpWatcher"}
        });
        world.execute_task(&add_watcher, &mut setup_ctx).unwrap();

        // AllyA acts at AV 54.1589 and changes BP, applying a 1-turn buff to AllyB.
        world.current_av = 54.1589;
        world.current_turn_entity = Some("AllyA".to_string());
        world.current_turn_id = 1;
        world.dispatch_listen_bp_change("AllyA", 1, 1).unwrap();
        assert!(
            world.modifier_engine.has_modifier("AllyB", "M_OneTurnBuff", None),
            "M_OneTurnBuff should be active on AllyB after AllyA's BP change"
        );

        // AllyB immediately takes a full turn at the exact same AV 54.1589 and reaches TurnEnd.
        // The 1-turn buff granted outside AllyB's own turn MUST tick down and expire.
        world.current_turn_entity = Some("AllyB".to_string());
        world.current_turn_id = 2;
        world.tick_life_step_with_lifecycle("TurnEnd", "AllyB").unwrap();
        assert!(
            !world.modifier_engine.has_modifier("AllyB", "M_OneTurnBuff", None),
            "1-turn buff applied during AllyA's action at the same AV must expire at AllyB's TurnEnd"
        );
    }

    #[test]
    fn test_depleted_personal_shield_destroys_modifier_and_fires_lifecycle() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Tank", 100.0, 2000.0, false));

        let ab_json = serde_json::json!({
            "Name": "Ab_ShieldLifecycleTest",
            "Modifiers": {
                "M_ShieldBuff": {
                    "Stacking": "Unique",
                    "_CallbackList": [
                        {
                            "Event": "OnDestroy",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                    "DynamicKey": "ShieldDestroyed",
                                    "Value": {"IsDynamic": false, "FixedValue": {"Value": 1}}
                                }
                            ]
                        }
                    ]
                }
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_ShieldLifecycleTest", &ab_json.to_string())
            .unwrap();

        let mut ctx = ExecutionContext::new("Tank", "Ab_ShieldLifecycleTest");
        let add_mod = serde_json::json!({
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "ModifierName": {"Value": "M_ShieldBuff"}
        });
        world.execute_task(&add_mod, &mut ctx).unwrap();

        // Attach a personal shield value of 500 to M_ShieldBuff and sync entity shield.
        let uid = *world
            .modifier_engine
            .owner_modifier_uids_slice("Tank", None)
            .first()
            .unwrap();
        world
            .modifier_engine
            .by_uid
            .get_mut(&uid)
            .unwrap()
            .shield_value = 500.0;
        world.get_entity_mut("Tank").unwrap().shield = 500.0;

        // Absorb 600 damage -> shield fully depleted (500 absorbed, 100 remaining).
        let (absorbed, remaining) = world.absorb_entity_shield("Tank", 600.0, false).unwrap();
        assert!((remaining - 100.0).abs() < 1e-6, "expected 100 remaining, got {remaining}");
        assert!((absorbed - 500.0).abs() < 1e-6, "expected 500 absorbed, got {absorbed}");
        assert!(
            !world.modifier_engine.has_modifier("Tank", "M_ShieldBuff", None),
            "depleted personal shield modifier uid={uid} should be destroyed"
        );
        let destroyed_flag = world
            .entity_dynamics
            .get(&("Tank".to_string(), dotnet_hash("ShieldDestroyed")))
            .copied()
            .unwrap_or(0.0);
        assert!(
            (destroyed_flag - 1.0).abs() < 1e-6,
            "OnDestroy callback must fire when personal shield is depleted"
        );
    }

    #[test]
    fn test_set_dynamic_value_by_bp_change_unclamped_delta() {
        let mut world = BattleWorld::new();
        world.sp.max_sp = 5;
        world.sp.current_sp = 4;
        world.add_entity(Entity::new(EntityId(1), "Sparkle", 100.0, 1000.0, false));

        let ab_json = serde_json::json!({
            "Name": "Ab_BpDeltaTest",
            "Modifiers": {
                "M_BpDeltaListener": {
                    "_CallbackList": [
                        {
                            "Event": "OnListenBpChange",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByBPChange",
                                    "DynamicKey": "ActualDelta"
                                },
                                {
                                    "$type": "RPG.GameCore.SetDynamicValueByBPChange",
                                    "DynamicKey": "RawDelta",
                                    "ValueType": "UnclampedDelta"
                                }
                            ]
                        }
                    ]
                }
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_BpDeltaTest", &ab_json.to_string())
            .unwrap();

        let mut ctx = ExecutionContext::new("Sparkle", "Ab_BpDeltaTest");
        let add_mod = serde_json::json!({
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "ModifierName": {"Value": "M_BpDeltaListener"}
        });
        world.execute_task(&add_mod, &mut ctx).unwrap();

        // Adding +4 SP when at 4/5 yields actual=+1, unclamped=+4.
        world.dispatch_listen_bp_change("Sparkle", 1, 4).unwrap();
        let actual = world
            .entity_dynamics
            .get(&("Sparkle".to_string(), dotnet_hash("ActualDelta")))
            .copied()
            .unwrap_or(-1.0);
        let raw = world
            .entity_dynamics
            .get(&("Sparkle".to_string(), dotnet_hash("RawDelta")))
            .copied()
            .unwrap_or(-1.0);
        assert!((actual - 1.0).abs() < 1e-6, "expected ActualDelta=1.0, got {actual}");
        assert!((raw - 4.0).abs() < 1e-6, "expected RawDelta=4.0, got {raw}");
    }

    #[test]
    fn test_pending_dead_enemies_included_during_multi_hit_attack() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Attacker", 100.0, 1000.0, false));
        world.add_entity(Entity::new(EntityId(2), "EnemyA", 100.0, 1000.0, true));
        world.add_entity(Entity::new(EntityId(3), "EnemyB", 100.0, 1000.0, true));

        // Simulate EnemyA killed by an earlier hit within the same attack (pending death).
        world.get_entity_mut("EnemyA").unwrap().current_hp = 0.0;
        world.sync_views();
        world
            .pending_dying_entities
            .push(("EnemyA".to_string(), "Attacker".to_string()));

        let ctx = ExecutionContext::new("Attacker", "");
        let target_all = serde_json::json!({"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"});

        world.include_pending_dead_enemies = false;
        let normal_targets =
            crate::vm::target_alias::resolve_target_type(&world, Some(&target_all), &ctx);
        assert_eq!(normal_targets, vec!["EnemyB".to_string()]);

        world.include_pending_dead_enemies = true;
        let multi_hit_targets =
            crate::vm::target_alias::resolve_target_type(&world, Some(&target_all), &ctx);
        assert_eq!(
            multi_hit_targets,
            vec!["EnemyA".to_string(), "EnemyB".to_string()]
        );
    }

    #[test]
    fn test_reduce_stance_ratio_reduces_by_max_toughness_ratio() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Attacker", 100.0, 1000.0, false));
        let mut boss = Entity::new(EntityId(2), "Boss", 100.0, 10000.0, true);
        boss.max_toughness = 720.0;
        boss.current_toughness = 720.0;
        world.add_entity(boss);

        let mut ctx = ExecutionContext::new("Attacker", "");
        let task = serde_json::json!({
            "$type": "RPG.GameCore.ReduceStanceRatio",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
            "ReduceValue": {"IsDynamic": false, "FixedValue": {"Value": 0.25}}
        });
        world.execute_task(&task, &mut ctx).unwrap();

        let cur = world.get_entity("Boss").unwrap().current_toughness;
        assert!(
            (cur - 540.0).abs() < 1e-6,
            "expected current_toughness=540.0 after 25% ReduceStanceRatio on 720, got {cur}"
        );

        // 0.99 fixed ratio (as in Monster_W4_Herta_00_Ability.json) clamps to 0 when exceeding remaining toughness
        let task_99 = serde_json::json!({
            "$type": "RPG.GameCore.ReduceStanceRatio",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
            "ReduceValue": {"IsDynamic": false, "FixedValue": {"Value": 0.99}}
        });
        world.execute_task(&task_99, &mut ctx).unwrap();
        assert!(world.get_entity("Boss").unwrap().current_toughness.abs() < 1e-6);
    }

    #[test]
    fn test_reduce_stance_ratio_dynamic_expr_and_broken_boundary() {
        let mut world = BattleWorld::new();
        world.add_entity(Entity::new(EntityId(1), "Attacker", 100.0, 1000.0, false));
        let mut alive = Entity::new(EntityId(2), "EnemyA", 100.0, 10000.0, true);
        alive.max_toughness = 300.0;
        alive.current_toughness = 300.0;
        world.add_entity(alive);
        let mut broken = Entity::new(EntityId(3), "EnemyB", 100.0, 10000.0, true);
        broken.max_toughness = 300.0;
        broken.current_toughness = 50.0;
        broken.is_broken = true;
        world.add_entity(broken);

        // Dynamic PostfixExpr reading dynamic float "StanceCut" = 0.99 on Attacker
        let h_cut = dotnet_hash("StanceCut");
        world
            .entity_dynamics
            .insert(("Attacker".to_string(), h_cut), 0.99);
        // OpCodes: [1, 0, 17] (PUSH_VAR 0, RET) -> base64 "AQAR"
        let mut ctx = ExecutionContext::new("Attacker", "");
        let task_dyn = serde_json::json!({
            "$type": "RPG.GameCore.ReduceStanceRatio",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
            "ReduceValue": {
                "IsDynamic": true,
                "PostfixExpr": {
                    "OpCodes": "AQAR",
                    "FixedValues": [],
                    "DynamicHashes": [h_cut]
                }
            }
        });
        world.execute_task(&task_dyn, &mut ctx).unwrap();

        let ea = world.get_entity("EnemyA").unwrap();
        assert!(
            (ea.current_toughness - 3.0).abs() < 1e-6,
            "expected EnemyA toughness=3.0 (1% of 300 after 0.99 dynamic cut), got {}",
            ea.current_toughness
        );
        assert!(!ea.is_broken, "0.99 ReduceStanceRatio must not break toughness");

        // Already-broken target must remain untouched
        let eb = world.get_entity("EnemyB").unwrap();
        assert!(
            (eb.current_toughness - 50.0).abs() < 1e-6,
            "broken target must not be modified by ReduceStanceRatio, got {}",
            eb.current_toughness
        );
    }

    #[test]
    fn test_set_monster_phase_does_not_emit_duplicate_custom_events() {
        let mut world = BattleWorld::new();
        let mut boss = Entity::new(EntityId(1), "Boss", 100.0, 1000.0, true);
        boss.monster_phase = 1;
        boss.phase_max_hps = vec![1000.0, 2000.0];
        boss.phase_max_toughnesses = vec![300.0, 600.0];
        boss.current_hp = 0.0;
        world.add_entity(boss);

        let ab_json = serde_json::json!({
            "Name": "Ab_PhaseCustomEventSpy",
            "Modifiers": {
                "M_PhaseSpy": {
                    "BehaviorFlagList": ["1006", "CustomEvent_MonsterChangePhaseTrigger", "KeepOnDeathrattle"],
                    "_CallbackList": [
                        {
                            "Event": "OnCustomEvent",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                    "ContextScope": "TargetEntity",
                                    "DynamicKey": {"Value": "CustomEventCount"},
                                    "Value": {"IsDynamic": false, "FixedValue": {"Value": 1.0}},
                                    "ModifyFunction": "Add"
                                }
                            ]
                        },
                        {
                            "Event": "OnMonsterPhaseChanged",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity"},
                                    "ContextScope": "TargetEntity",
                                    "DynamicKey": {"Value": "PhaseChangedCount"},
                                    "Value": {"IsDynamic": false, "FixedValue": {"Value": 1.0}},
                                    "ModifyFunction": "Add"
                                }
                            ]
                        }
                    ]
                }
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_PhaseCustomEventSpy", &ab_json.to_string())
            .unwrap();

        let mut ctx = ExecutionContext::new("Boss", "Ab_PhaseCustomEventSpy");
        let add_mod = serde_json::json!({
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "AliveOnly": false,
            "ModifierName": {"Value": "M_PhaseSpy"}
        });
        world.execute_task(&add_mod, &mut ctx).unwrap();

        let set_phase = serde_json::json!({
            "$type": "RPG.GameCore.SetMonsterPhase",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "SetMode": "Inc"
        });
        world.execute_task(&set_phase, &mut ctx).unwrap();

        let b = world.get_entity("Boss").unwrap();
        assert_eq!(b.monster_phase, 2);
        assert!((b.current_hp - 2000.0).abs() < 1e-6);
        let custom_cnt = world
            .entity_dynamics
            .get(&("Boss".to_string(), dotnet_hash("CustomEventCount")))
            .copied()
            .unwrap_or(0.0);
        let phase_cnt = world
            .entity_dynamics
            .get(&("Boss".to_string(), dotnet_hash("PhaseChangedCount")))
            .copied()
            .unwrap_or(0.0);
        assert!(
            custom_cnt.abs() < 1e-6,
            "SetMonsterPhase must not synthetically fire CustomEvent 13/8 (owned by Monster_ChangePhase); got {custom_cnt}"
        );
        assert!(
            (phase_cnt - 1.0).abs() < 1e-6,
            "SetMonsterPhase must dispatch OnMonsterPhaseChanged once; got {phase_cnt}"
        );
    }

    #[test]
    fn test_change_battle_event_owner_updates_summoner_dynamics_and_event() {
        let mut world = BattleWorld::new();
        let ally_a = Entity::new(EntityId(1), "AllyA", 100.0, 3000.0, false);
        let ally_b = Entity::new(EntityId(2), "AllyB", 100.0, 3000.0, false);
        let mut be = Entity::new(EntityId(3), "BattleEvent_9901", 165.0, 1.0, false);
        be.is_battle_event = true;
        be.is_countdown = true;
        be.master_name = Some("AllyA".to_string());
        world.add_entity(ally_a);
        world.add_entity(ally_b);
        world.add_entity(be);

        let ab_json = serde_json::json!({
            "Name": "Ab_BEOwnerSpy",
            "Modifiers": {
                "M_BEOwnerSpy": {
                    "_CallbackList": [
                        {
                            "Event": "OnOwnerChanged",
                            "CallbackConfig": [
                                {
                                    "$type": "RPG.GameCore.SetDynamicValue",
                                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "ModifierOwnerEntity.GetSummoner"},
                                    "DynamicKey": {"Value": "OwnerChangedHit"},
                                    "Value": {"FixedValue": {"Value": 1.0}}
                                }
                            ]
                        }
                    ]
                }
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_BEOwnerSpy", &ab_json.to_string())
            .unwrap();

        let mut ctx = ExecutionContext::new("AllyA", "Ab_BEOwnerSpy");
        let add_mod = serde_json::json!({
            "$type": "RPG.GameCore.AddModifier",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "BattleEvent_9901"},
            "ModifierName": {"Value": "M_BEOwnerSpy"}
        });
        world.execute_task(&add_mod, &mut ctx).unwrap();

        ctx.ability_target_ids = vec!["AllyB".to_string()];
        let change_owner = serde_json::json!({
            "$type": "RPG.GameCore.ChangeBattleEventOwner",
            "BattleEvent": {"$type": "RPG.GameCore.TargetAlias", "Alias": "BattleEvent_9901"},
            "Owner": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AbilityTargetEntity"},
            "DynamicValues": {
                "MDF_Stance": {"FixedValue": {"Value": 20.0}}
            }
        });
        world.execute_task(&change_owner, &mut ctx).unwrap();

        let be_ent = world.get_entity("BattleEvent_9901").unwrap();
        assert_eq!(be_ent.master_name.as_deref(), Some("AllyB"));
        assert_eq!(
            world.entity_dynamics.get(&("BattleEvent_9901".to_string(), dotnet_hash("MDF_Stance"))).copied(),
            Some(20.0)
        );
        assert_eq!(
            world.entity_dynamics.get(&("AllyB".to_string(), dotnet_hash("OwnerChangedHit"))).copied(),
            Some(1.0),
            "OnOwnerChanged must fire after updating summoner so ModifierOwnerEntity.GetSummoner resolves to AllyB"
        );
    }

    #[test]
    fn test_set_and_remove_bp_feature() {
        let mut world = BattleWorld::new();
        let boss = Entity::new(crate::entity::EntityId(1), "BossSam", 100.0, 1000.0, true);
        world.add_entity(boss);
        let ab_json = serde_json::json!({
            "Name": "Ab_BpFeatureTest",
            "Modifiers": {
                "M_BurningBP": {}
            }
        });
        std::sync::Arc::make_mut(&mut world.bundle)
            .load_ability_json("Ab_BpFeatureTest", &ab_json.to_string())
            .unwrap();

        let mut ctx = ExecutionContext::new("BossSam", "Ab_BpFeatureTest");
        let set_task = serde_json::json!({
            "$type": "RPG.GameCore.SetBpFeature",
            "SpecialBpFeature": {
                "ModifierName": "M_BurningBP",
                "DisplayStyle": "SamBurning"
            }
        });
        world.execute_task(&set_task, &mut ctx).unwrap();
        assert!(
            !world
                .modifier_engine
                .get_owner_modifier_uids("BossSam", Some("M_BurningBP"))
                .is_empty(),
            "SetBpFeature should attach SpecialBpFeature.ModifierName to owner"
        );

        let rm_task = serde_json::json!({
            "$type": "RPG.GameCore.RemoveBpFeature",
            "ModifierNameOfSpeicalBp": "M_BurningBP"
        });
        world.execute_task(&rm_task, &mut ctx).unwrap();
        assert!(
            world
                .modifier_engine
                .get_owner_modifier_uids("BossSam", Some("M_BurningBP"))
                .is_empty(),
            "RemoveBpFeature should destroy the attached BP feature modifier"
        );
    }

    #[test]
    fn test_sync_views_fast_dirty_tracking_and_arc_template_ctx() {
        let mut world = BattleWorld::new();
        let mut ally = Entity::new(crate::entity::EntityId(1), "AllyA", 120.0, 2000.0, false);
        ally.element = "Fire".to_string();
        ally.master_name = Some("Owner1".to_string());
        let mut enemy = Entity::new(crate::entity::EntityId(2), "EnemyB", 100.0, 5000.0, true);
        enemy.weaknesses = vec!["Ice".to_string()];
        world.add_entity(ally);
        world.add_entity(enemy);

        world.sync_views_fast();
        assert_eq!(world.entity_views.len(), 2);
        assert_eq!(world.entity_views[0].master_name.as_deref(), Some("Owner1"));
        assert_eq!(world.entity_views[1].weaknesses, vec!["Ice".to_string()]);
        assert_eq!(world.entity_views[1].current_hp, 5000.0);

        // Live scalar mutations must still propagate on sync_views_fast without mark_views_dirty
        if let Some(e) = world.get_entity_mut("EnemyB") {
            e.current_hp = 2500.0;
            e.is_broken = true;
            e.is_departed = true;
        }
        world.sync_views_fast();
        assert_eq!(world.entity_views[1].current_hp, 2500.0);
        assert!(world.entity_views[1].is_broken);
        assert!(world.entity_views[1].is_departed);
        if let Some(e) = world.get_entity_mut("EnemyB") {
            e.is_departed = false;
        }
        world.sync_views_fast();
        assert!(!world.entity_views[1].is_departed);

        // Base stat mutation (speed / max_hp) must recompute views
        if let Some(e) = world.get_entity_mut("AllyA") {
            e.base_speed = 150.0;
            e.base_max_hp = 3000.0;
        }
        world.sync_views_fast();
        assert!((world.entity_views[0].speed - 150.0).abs() < 1e-9);
        assert!((world.entity_views[0].max_hp - 3000.0).abs() < 1e-9);

        // External link mutation caught by full sync_views()
        if let Some(e) = world.get_entity_mut("AllyA") {
            e.master_name = Some("Owner2".to_string());
        }
        world.sync_views();
        assert_eq!(world.entity_views[0].master_name.as_deref(), Some("Owner2"));

        // Weakness implant, skill_tags, and unselectable_by_teams via mark_views_dirty / ops
        let mut ctx = ExecutionContext::new("AllyA", "Ab_Test");
        let stack_weak = serde_json::json!({
            "$type": "RPG.GameCore.StackWeakness",
            "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"},
            "OPType": "Add",
            "WeakList": ["Fire"]
        });
        world.execute_task(&stack_weak, &mut ctx).unwrap();
        world.sync_views_fast();
        assert!(world.entity_views[1].weaknesses.contains(&"Fire".to_string()));

        if let Some(e) = world.get_entity_mut("EnemyB") {
            e.skill_tags
                .entry("Skill01".to_string())
                .or_default()
                .push((8, 1));
            e.unselectable_by_teams.insert("TeamLight".to_string());
        }
        world.mark_views_dirty();
        world.sync_views_fast();
        assert_eq!(
            world.entity_views[1]
                .skill_tags
                .get("Skill01")
                .map(Vec::as_slice),
            Some(&[(8, 1)][..])
        );
        assert!(world.entity_views[1]
            .unselectable_by_teams
            .contains(&"TeamLight".to_string()));

        // Spawn and despawn update view length and slots
        let extra = Entity::new(crate::entity::EntityId(3), "EnemyC", 90.0, 1000.0, true);
        world.add_entity(extra);
        world.sync_views_fast();
        assert_eq!(world.entity_views.len(), 3);
        world.entities.remove(1);
        world.sync_views_fast();
        assert_eq!(world.entity_views.len(), 2);
        assert_eq!(world.entity_views[1].name, "EnemyC");

        // build_template_sub_ctx shares Arc for template_param_sequences and template_param_target_spec
        let tpl_node = serde_json::json!({
            "ParamTarget": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
            "TemplateParamSequences": {
                "SeqA": [{"$type": "RPG.GameCore.WaitSeconds", "Second": 0.0}]
            }
        });
        let sub = world.build_template_sub_ctx(tpl_node.as_object().unwrap(), &ctx, "TplA");
        let sub_clone = sub.clone_with_param(Some("AllyA".to_string()));
        assert!(std::sync::Arc::ptr_eq(
            sub.template_param_target_spec.as_ref().unwrap(),
            sub_clone.template_param_target_spec.as_ref().unwrap()
        ));
        assert!(std::sync::Arc::ptr_eq(
            sub.template_param_sequences.as_ref().unwrap(),
            sub_clone.template_param_sequences.as_ref().unwrap()
        ));
    }

    #[test]
    fn test_views_dirty_mask_partial_and_full_sync() {
        let mut world = BattleWorld::new();
        let a = Entity::new(crate::entity::EntityId(1), "Ally0", 120.0, 2000.0, false);
        let b = Entity::new(crate::entity::EntityId(2), "Enemy1", 100.0, 5000.0, true);
        world.add_entity(a);
        world.add_entity(b);
        world.sync_views_fast();
        assert_eq!(world.views_dirty_mask, 0);

        if let Some(e) = world.get_entity_mut("Enemy1") {
            e.current_hp = 3210.0;
        }
        assert_eq!(world.views_dirty_mask, 1u64 << 1);
        world.sync_views_fast();
        assert_eq!(world.views_dirty_mask, 0);
        assert_eq!(world.entity_views[0].current_hp, 2000.0);
        assert_eq!(world.entity_views[1].current_hp, 3210.0);

        world.mark_entities_dirty();
        assert_eq!(world.views_dirty_mask, u64::MAX);
        world.sync_views_fast();
        assert_eq!(world.views_dirty_mask, 0);
    }

    #[test]
    fn test_batch1_missing_operators_semantics() {
        let mut world = BattleWorld::new();
        let mut a1 = Entity::new(crate::entity::EntityId(1), "A1", 100.0, 1000.0, false);
        a1.current_hp = 300.0;
        a1.distance_remaining = 5000.0;
        a1.spawn_seq = 1;
        a1.element = "Wind".to_string();
        let mut a2 = Entity::new(crate::entity::EntityId(2), "A2", 100.0, 1000.0, false);
        a2.current_hp = 900.0;
        a2.distance_remaining = 8000.0;
        a2.spawn_seq = 2;
        let mut e1 = Entity::new(crate::entity::EntityId(3), "E1", 100.0, 5000.0, true);
        e1.is_enemy = true;
        e1.base_weaknesses = Some(vec!["Wind".to_string()]);
        e1.weaknesses = vec!["Wind".to_string(), "Ice".to_string(), "Quantum".to_string()];
        e1.max_toughness = 30.0;
        e1.current_toughness = 30.0;
        e1.distance_remaining = 2000.0;
        e1.spawn_seq = 3;
        world.entities.push(a1);
        world.entities.push(a2);
        world.entities.push(e1);
        world.hp_shared_groups.insert("E1".to_string(), "Boss".to_string());
        std::sync::Arc::make_mut(&mut world.bundle).load_ability_json("Ab_M", r#"{"Modifiers":{"M_Mark":{"Stacking":"Multiple"}}}"#).unwrap();
        world.modifier_engine.add_modifier(
            &world.bundle,
            crate::vm::modifier_engine::AddModifierParams {
                owner_id: "E1",
                caster_id: "A1",
                mod_name: "M_Mark",
                ability_name: "Ab_M",
                count: Some(4),
                ..Default::default()
            },
            |_| 0.0,
        );
        world.sync_views();

        let mut ctx = ExecutionContext::new("A1", "Ab_M");
        ctx.current_skill_type = "Normal".to_string();
        ctx.custom_strings.insert("Tag".to_string(), "Yes".to_string());

        // SetDynamicValueByWeaknessCount (All=3, Original=1, Added=2)
        for (wf, exp) in [("All", 3.0), ("Original", 1.0), ("Added", 2.0)] {
            let t = serde_json::json!({
                "$type": "RPG.GameCore.SetDynamicValueByWeaknessCount",
                "ContextScope": "ContextAbility",
                "DynamicKey": "_WC",
                "WeaknessFilter": wf,
                "TargetType": {"Alias": "AllEnemy"}
            });
            world.execute_task(&t, &mut ctx).unwrap();
            assert_eq!(ctx.local_dynamics.get(&dotnet_hash("_WC")).copied(), Some(exp));
        }

        // LockTargetActionDelay
        let lock_t = serde_json::json!({
            "$type": "RPG.GameCore.LockTargetActionDelay",
            "Lock": true,
            "TargetType": {"Alias": "AllEnemy"}
        });
        world.execute_task(&lock_t, &mut ctx).unwrap();
        assert!(world.get_entity("E1").unwrap().action_delay_locked);
        let unlock_t = serde_json::json!({
            "$type": "RPG.GameCore.LockTargetActionDelay",
            "Lock": false,
            "TargetType": {"Alias": "AllEnemy"}
        });
        world.execute_task(&unlock_t, &mut ctx).unwrap();
        assert!(!world.get_entity("E1").unwrap().action_delay_locked);

        // TriggerBreak
        let brk_t = serde_json::json!({
            "$type": "RPG.GameCore.TriggerBreak",
            "TargetType": {"Alias": "AllEnemy"}
        });
        world.execute_task(&brk_t, &mut ctx).unwrap();
        assert!(world.get_entity("E1").unwrap().is_broken);

        // Predicates
        let p_min = serde_json::json!({
            "$type": "RPG.GameCore.ByIsPropertyValueMinOrMax",
            "TargetType": {"Alias": "Caster"},
            "CompareTargetType": {"Alias": "AllTeamMember"},
            "PropertyRatioType": "HPRatio"
        });
        assert!(eval_predicate(&world, Some(&p_min), &ctx).unwrap());
        let p_hp_sub = serde_json::json!({
            "$type": "RPG.GameCore.ByIsSubTargetOfHpSharedGroup",
            "TargetType": {"Alias": "AllEnemy"}
        });
        assert!(eval_predicate(&world, Some(&p_hp_sub), &ctx).unwrap());
        assert!(!eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByTurnOwnerHasActionInTurn"})), &ctx).unwrap());
        world.turn_primary_action_done = true;
        assert!(eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByTurnOwnerHasActionInTurn"})), &ctx).unwrap());
        assert!(eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByIsCurrentSkillActive", "TargetType": {"Alias": "Caster"}})), &ctx).unwrap());
        assert!(eval_predicate(&world, Some(&serde_json::json!({"$type": "RPG.GameCore.ByContainCustomString", "Key": "Tag"})), &ctx).unwrap());
        assert!(eval_predicate(&world, Some(&serde_json::json!({
            "$type": "RPG.GameCore.ByCompareCustomString",
            "CompareType": "Equal",
            "LeftValue": {"Custom": true, "Key": "Tag"},
            "RightValue": {"Value": "Yes"}
        })), &ctx).unwrap());

        // TargetTypes
        let sort_spec = serde_json::json!({
            "$type": "RPG.GameCore.TargetSequence",
            "Sequence": [
                {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllLightTeam+AllEnemy"},
                {"$type": "RPG.GameCore.TargetSortByModifierValue", "ModifierName": "M_Mark", "ValueType": "Layer", "HighestFirst": true}
            ]
        });
        assert_eq!(resolve_target_type(&world, Some(&sort_spec), &ctx).first().map(String::as_str), Some("E1"));

        // Action bar order: E1 (2000) < A1 (5000) < A2 (8000)
        let adj_spec = serde_json::json!({
            "$type": "RPG.GameCore.TargetSequence",
            "Sequence": [
                {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                {"$type": "RPG.GameCore.TargetMapActionBarAdjoinEntityList", "ContainsSource": false, "LessMaxCount": {"FixedValue": {"Value": 1}}, "GreaterMaxCount": {"FixedValue": {"Value": 1}}}
            ]
        });
        let adj = resolve_target_type(&world, Some(&adj_spec), &ctx);
        assert_eq!(adj, vec!["E1".to_string(), "A2".to_string()]);
    }
}
