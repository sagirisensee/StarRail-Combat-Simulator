//! Official ConfigAbility Task Executor & BattleWorld Host (Phase 2 Part 2).
//!
//! Integrates `Entity`, `StatusManager`, `ModifierEngine`, `SkillPointManager`,
//! `ActionScheduler`, `TargetAlias`, `Predicate`, and `DamageCalculator` into a
//! single zero-GIL Rust execution engine.

use crate::damage::{calculate_damage, CritMode, DamageBreakdown, DamageInput};
use crate::entity::{Entity, EntityId};
use crate::expr::{dotnet_hash, eval_compiled_expr};
use crate::priority_table::{ActionKind, ActionScheduleCategory, DamageType};
use crate::scheduler::ActionScheduler;
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::ir::{
    parse_hash_from_value, parse_postfix_expr, CompiledAbilityBundle, DynamicFloatSpec,
};
use crate::vm::modifier_engine::{
    convert_property_pair, element_penetrate_prop, is_max_hp_affecting_prop, AddModifierParams,
    ModifierEngine,
};
use crate::vm::predicates::{compare_values, eval_predicate, normalize_element, str_val, PredicateWorld};
use crate::vm::target_alias::{
    resolve_target_type, ExecutionContext, TargetEntityView, TargetWorld,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

fn resolve_custom_str(val: Option<&Value>, ctx: &ExecutionContext) -> String {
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

#[derive(Debug)]
pub struct CloneMutex<T>(std::sync::Mutex<T>);

impl<T> CloneMutex<T> {
    pub fn new(val: T) -> Self {
        Self(std::sync::Mutex::new(val))
    }
    pub fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, T>> {
        self.0.lock()
    }
}

impl<T: Clone> Clone for CloneMutex<T> {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(self.0.lock().unwrap().clone()))
    }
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

#[derive(Debug, Clone)]
pub struct BattleWorld {
    pub entities: Vec<Entity>,
    entity_views: Vec<TargetEntityView>,
    pub next_spawn_seq: usize,
    pub status_mgr: StatusManager,
    pub modifier_engine: ModifierEngine,
    pub sp: SkillPointManager,
    pub scheduler: ActionScheduler,
    pub bundle: std::sync::Arc<CompiledAbilityBundle>,

    pub entity_dynamics: FxHashMap<(String, i32), f64>,
    pub equip_dynamics: FxHashMap<(String, String, i32), f64>,
    pub control_skill_mapping: FxHashMap<(String, String), String>,
    pub turn_control_skill_snapshot: FxHashMap<String, String>,
    pub pending_use_skill_one_more: FxHashMap<String, Vec<String>>,
    pub named_targets_map: FxHashMap<String, Vec<String>>,
    pub dynamic_entity_params: FxHashMap<(String, String), Vec<String>>,
    pub rank_activated: FxHashSet<(String, i32)>,
    pub non_negative_dynamics: FxHashSet<(String, i32)>,

    pub ready_queue: Vec<String>,
    pub natural_due_names: FxHashSet<String>,
    pub pending_turn_reset_distance: Option<f64>,
    pub pending_turn_set_delay_dist: Option<f64>,
    pub pending_turn_immediate_jump: bool,
    pub turn_primary_action_done: bool,
    last_apc_val: FxHashMap<(u64, usize), f64>,
    watch_depth: u32,
    task_depth: u32,
    task_trace: Vec<String>,
    active_listener_events: FxHashSet<(u64, String)>,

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
    pub enemy_skill_sp_hit_bases: FxHashMap<String, Vec<(String, f64)>>,
    pub skill_usage_turn: FxHashMap<(String, String), i64>,
    pub global_skill_usage_turn: FxHashMap<(i32, String), i64>,
    pub skill_meta_for_cooldown: FxHashMap<(String, String), (i32, i32)>,
    pub stage_type: String,
    pub stage_id: i32,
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
    pub pending_elation_starts: Vec<PendingElationStart>,
    pub pending_elation_echo_add: Option<PendingElationEchoAdd>,
    pub crit_mode: CritMode,
    /// Optional V2 GT crit oracle queues keyed by `(round(av * 100), attacker_base)` -> `Vec<(is_crit, ability_name, target_name)>`.
    pub crit_oracle_queues: FxHashMap<(i64, String), Vec<(bool, String, String)>>,
    /// Optional V2 GT random-retarget / bounce oracle: `(av, caster_name, target_name, servant_only, used)`.
    pub enemy_retarget_oracle: CloneMutex<Vec<(f64, String, String, bool, bool)>>,
    /// Optional V2 GT BattleEvent (Aha / neutral) retarget oracle: `(av, target_name, used)`.
    pub battle_event_retarget_oracle: CloneMutex<Vec<(f64, String, bool)>>,
    /// Optional V2 GT modifier-add retarget oracle: `(av, caster_name, owner_name, mod_name, used)`.
    pub mod_add_retarget_oracle: CloneMutex<Vec<(f64, String, String, String, bool)>>,
    /// Optional V2 GT ally retarget picks `(av, caster_uid, target_avatar_uid, used)`.
    pub ally_retarget_oracle: CloneMutex<Vec<(f64, i32, i32, bool)>>,
    pub ally_retarget_enemy_uids: FxHashSet<i32>,
    /// Batching guard for multi-target `Retarget` + `ModifyActionDelay` ready-queue ordering.
    pub in_retarget_ready_batch: bool,
    pub retarget_deferred_ready: Vec<String>,
    /// Optional V2 GT enemy death order for `Retarget(ByRandom)` without `MaxNumber`: `(av, enemy_name)`.
    pub enemy_death_order_oracle: Vec<(f64, String)>,
    /// Optional V2 GT enemy target plan mirrored from TurnSimulator for enemy `Retarget(ByRandom)`.
    pub enemy_target_plan: Vec<(f64, String, Vec<Vec<String>>)>,
    pub current_enemy_sub_idx: usize,
    pub current_enemy_plan_idx: Option<usize>,
    pub current_enemy_skill_has_damage: bool,
    /// Active Aha (BattleEvent 70001) Skill41 bounce replay state.
    pub aha_active: bool,
    pub aha_be_name: String,
    pub aha_bounces: Vec<(String, String, bool)>,
    pub aha_bounce_cursor: usize,
    pub aha_current_bounce: CloneMutex<Option<(String, String, bool)>>,
    /// Optional V2 GT RandomConfig draw oracle: `(av, caster_uid, branch, used)`.
    pub random_config_oracle: CloneMutex<Vec<(f64, i32, usize, bool)>>,
    /// Optional V2 GT ByRandomChance trigger oracle: `(av, caster_uid, used)`.
    pub random_chance_oracle_enabled: bool,
    pub random_chance_oracle: CloneMutex<Vec<(f64, i32, bool)>>,
    /// Enemy entity name -> V2 log entity UID mapping for oracle resolution.
    pub enemy_uid_by_name: FxHashMap<String, i32>,
    /// Optional V2 GT modifier truth stream for `AddModifier` / `ByRandomChance` / `RandomConfig`.
    pub v2_modifier_oracle_enabled: bool,
    pub v2_modifier_oracle_events: Vec<(f64, String, String, String, bool)>,
    /// Full V2 modifier timeline `(av, is_resist, caster, owner, mod_name, layer, flags, used)`.
    pub v2_modifier_timeline: CloneMutex<Vec<(f64, bool, String, String, String, i32, Vec<String>, bool)>>,
    /// AVs where V2 log observed an enemy action advance (used to disambiguate unobservable RandomConfig branches).
    pub v2_enemy_advance_avs: Vec<f64>,
    pub v2_enemy_spawns: Vec<(f64, i32, String)>,
    pub used_v2_spawn_indices: FxHashSet<usize>,
    pub pending_layer_bonus_hint: Option<(Vec<String>, i32)>,
    pub pending_chance_hint_mods: Vec<String>,
    pub character_id_groups: FxHashMap<String, FxHashSet<i32>>,
    /// Generic MazeBuff ID -> `[(ability_name, params)]` table for `ShowBattleCardBuffSelection`.
    pub maze_buff_abilities: FxHashMap<i64, Vec<(String, Vec<f64>)>>,
    /// Optional replay oracle: `(av, maze_buff_id)` pairs confirmed as LightSelection.
    pub card_buff_confirmed_light: Vec<(f64, i64)>,
    /// Optional replay oracle: `(av, maze_buff_id)` pairs observed as DarkSelection (eliminates matching group).
    pub card_buff_observed_dark: Vec<(f64, i64)>,
    /// Optional replay oracle: `(av, target_uid, delay_av_delta, used)` for `ByRandomChance` + `ModifyActionDelay` branches.
    pub enemy_action_delay_deltas: Vec<(f64, i32, f64, bool)>,
    /// Generic `ConfigCommonSkillPool` registry: `pool_name -> Vec<CommonSkillDef>`.
    pub common_skill_pools: FxHashMap<String, Vec<CommonSkillDef>>,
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

    pub invasion_monster_params: Vec<f64>,
    pub invasion_monster_rules: FxHashMap<i32, Vec<bool>>,
    pub invasion_spawn_counts: CloneMutex<FxHashMap<i32, usize>>,
    pub invasion_target_cache: CloneMutex<FxHashMap<String, bool>>,
    pub challenge_turns_elapsed: u32,
    pub active_battle_event_ids: FxHashSet<i32>,
    pub pending_inserts: Vec<PendingInsertAbility>,
    pub pending_insert_actions: Vec<PendingInsertAction>,
    pub in_insert_action: bool,
    pub pending_deathrattle_together: i32,

    pub attack_scope_depth: u32,
    pub attack_seq: u64,
    pub in_after_attack: bool,
    pub pending_limbo_after_dying: Vec<(String, String)>,
    pub include_limbo: bool,
    pub include_phase_limbo: bool,
    pub prepare_attack_fired: FxHashSet<(u64, String)>,
    pub before_being_attacked_fired: FxHashSet<(u64, String, String)>,
    pub attack_blocked_targets: FxHashSet<String>,
    pub attack_targets_by_attacker: FxHashMap<String, Vec<String>>,
    pub pending_after_attack: Option<PendingAfterAttack>,
    pub merged_attack_scope_active: bool,
    pub regard_as_attack_types: FxHashMap<(String, String, String), String>,

    pub summon_blueprints: FxHashMap<i32, SummonMonsterBlueprint>,
    pub summon_seq_by_caster: FxHashMap<String, usize>,
    pub summon_seq_by_name: FxHashMap<String, usize>,
    pub newly_summoned_enemies: Vec<(String, Option<String>)>,
    pub next_summon_eid: u32,

    pub is_infinite_wave: bool,
    pub infinite_wave_pool: Vec<(SummonMonsterBlueprint, i32)>,
    pub infinite_wave_cursor: usize,
    pub infinite_wave_max_count: usize,
    pub infinite_wave_max_field: usize,
    pub infinite_seen_names: FxHashMap<String, usize>,
    pub recorded_formation_slots: Vec<i32>,
    /// Diagnostic log of infinite-wave spawns: `(av, name, assigned_slot, remaining_recorded_slots)`.
    pub infinite_spawn_diag: Vec<(f64, String, usize, Vec<i32>)>,
    /// Diagnostic log of defer_insert_death checks when a dying enemy has a pending non-limbo insert:
    /// `(av, tid, killer_id, has_pending_elation, deferred, queue_summary)`.
    pub defer_kill_diag: Vec<(f64, String, String, bool, bool, String)>,
    /// Diagnostic log of Debuff `OnModifierOnStack` events: `(av, owner_id, mod_name, caster_id)`.
    pub debuff_stack_diag: Vec<(f64, String, String, String)>,
    pub diag_trace_enabled: bool,
    pub delay_diag: Vec<(f64, String, f64, f64, String, String, Vec<String>)>,
    pub removed_from_formation: FxHashSet<String>,

    pub battle_event_blueprints: FxHashMap<i32, BattleEventBlueprint>,
    pub battle_event_skills: FxHashMap<String, FxHashMap<String, BattleEventSkillMeta>>,
    pub battle_event_default_skill: FxHashMap<String, String>,
    pub servant_blueprints: FxHashMap<i32, ServantBlueprint>,
    pub avatar_change_blueprints: FxHashMap<i32, AvatarChangeBlueprint>,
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
    pub entity_skill_props: FxHashMap<(String, String), FxHashMap<String, f64>>,

    pub damage_log: Vec<DamageEventRecord>,
    pub record_break_damage: bool,
    pub task_count: u64,
    pub strict_unknown_tasks: bool,
    pub unhandled_task_counts: std::collections::BTreeMap<String, usize>,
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
            next_spawn_seq: 0,
            status_mgr: StatusManager::new(),
            modifier_engine: ModifierEngine::new(),
            sp: SkillPointManager::new(3, 5, false),
            scheduler: ActionScheduler::new(),
            bundle: std::sync::Arc::new(CompiledAbilityBundle::new()),
            entity_dynamics: FxHashMap::default(),
            equip_dynamics: FxHashMap::default(),
            control_skill_mapping: FxHashMap::default(),
            turn_control_skill_snapshot: FxHashMap::default(),
            pending_use_skill_one_more: FxHashMap::default(),
            named_targets_map: FxHashMap::default(),
            dynamic_entity_params: FxHashMap::default(),
            rank_activated: FxHashSet::default(),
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
            enemy_skill_sp_hit_bases: FxHashMap::default(),
            skill_usage_turn: FxHashMap::default(),
            global_skill_usage_turn: FxHashMap::default(),
            skill_meta_for_cooldown: FxHashMap::default(),
            stage_type: String::new(),
            stage_id: 0,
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
            pending_elation_starts: Vec::new(),
            pending_elation_echo_add: None,
            crit_mode: CritMode::Expected,
            crit_oracle_queues: FxHashMap::default(),
            enemy_retarget_oracle: CloneMutex::new(Vec::new()),
            battle_event_retarget_oracle: CloneMutex::new(Vec::new()),
            mod_add_retarget_oracle: CloneMutex::new(Vec::new()),
            ally_retarget_oracle: CloneMutex::new(Vec::new()),
            ally_retarget_enemy_uids: FxHashSet::default(),
            in_retarget_ready_batch: false,
            retarget_deferred_ready: Vec::new(),
            enemy_death_order_oracle: Vec::new(),
            enemy_target_plan: Vec::new(),
            current_enemy_sub_idx: 0,
            current_enemy_plan_idx: None,
            current_enemy_skill_has_damage: true,
            aha_active: false,
            aha_be_name: String::new(),
            aha_bounces: Vec::new(),
            aha_bounce_cursor: 0,
            aha_current_bounce: CloneMutex::new(None),
            random_config_oracle: CloneMutex::new(Vec::new()),
            random_chance_oracle_enabled: false,
            random_chance_oracle: CloneMutex::new(Vec::new()),
            enemy_uid_by_name: FxHashMap::default(),
            v2_modifier_oracle_enabled: false,
            v2_modifier_oracle_events: Vec::new(),
            v2_modifier_timeline: CloneMutex::new(Vec::new()),
            v2_enemy_advance_avs: Vec::new(),
            v2_enemy_spawns: Vec::new(),
            used_v2_spawn_indices: FxHashSet::default(),
            pending_layer_bonus_hint: None,
            pending_chance_hint_mods: Vec::new(),
            character_id_groups: FxHashMap::default(),
            maze_buff_abilities: FxHashMap::default(),
            card_buff_confirmed_light: Vec::new(),
            card_buff_observed_dark: Vec::new(),
            enemy_action_delay_deltas: Vec::new(),
            common_skill_pools: FxHashMap::default(),
            common_skills: FxHashMap::default(),
            auto_use_bound_ultra_skills: FxHashMap::default(),
            auto_use_entity_ultra_skills: FxHashMap::default(),
            in_auto_ultra: FxHashSet::default(),
            auto_ult: false,
            invasion_monster_params: Vec::new(),
            invasion_monster_rules: FxHashMap::default(),
            invasion_spawn_counts: CloneMutex::new(FxHashMap::default()),
            invasion_target_cache: CloneMutex::new(FxHashMap::default()),
            challenge_turns_elapsed: 0,
            active_battle_event_ids: FxHashSet::default(),
            pending_inserts: Vec::new(),
            pending_insert_actions: Vec::new(),
            in_insert_action: false,
            pending_deathrattle_together: 0,
            attack_scope_depth: 0,
            attack_seq: 0,
            in_after_attack: false,
            pending_limbo_after_dying: Vec::new(),
            include_limbo: false,
            include_phase_limbo: false,
            prepare_attack_fired: FxHashSet::default(),
            before_being_attacked_fired: FxHashSet::default(),
            attack_blocked_targets: FxHashSet::default(),
            attack_targets_by_attacker: FxHashMap::default(),
            pending_after_attack: None,
            merged_attack_scope_active: false,
            regard_as_attack_types: FxHashMap::default(),
            summon_blueprints: FxHashMap::default(),
            summon_seq_by_caster: FxHashMap::default(),
            summon_seq_by_name: FxHashMap::default(),
            newly_summoned_enemies: Vec::new(),
            next_summon_eid: 100_000,
            is_infinite_wave: false,
            infinite_wave_pool: Vec::new(),
            infinite_wave_cursor: 0,
            infinite_wave_max_count: 0,
            infinite_wave_max_field: 5,
            infinite_seen_names: FxHashMap::default(),
            recorded_formation_slots: Vec::new(),
            infinite_spawn_diag: Vec::new(),
            defer_kill_diag: Vec::new(),
            debuff_stack_diag: Vec::new(),
            diag_trace_enabled: false,
            delay_diag: Vec::new(),
            removed_from_formation: FxHashSet::default(),
            battle_event_blueprints: FxHashMap::default(),
            battle_event_skills: FxHashMap::default(),
            battle_event_default_skill: FxHashMap::default(),
            servant_blueprints: FxHashMap::default(),
            avatar_change_blueprints: FxHashMap::default(),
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
            entity_skill_props: FxHashMap::default(),
            damage_log: Vec::new(),
            record_break_damage: false,
            task_count: 0,
            strict_unknown_tasks: false,
            unhandled_task_counts: std::collections::BTreeMap::new(),
        }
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
            if self.diag_trace_enabled {
                self.delay_diag.push((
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
        if self.diag_trace_enabled {
            self.delay_diag.push((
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

    fn json_mentions_param_entity(v: &Value) -> bool {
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

    fn json_uses_param_entity(v: &Value) -> bool {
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

    pub fn record_infinite_seen_name(&mut self, full_name: &str) {
        let (base, num) = if let Some((b, s)) = full_name.rsplit_once('_') {
            if let Ok(n) = s.parse::<usize>() {
                (b, n)
            } else {
                (full_name, 1)
            }
        } else {
            (full_name, 1)
        };
        let entry = self
            .infinite_seen_names
            .entry(base.to_string())
            .or_insert(0);
        if num > *entry {
            *entry = num;
        }
    }

    pub fn alloc_infinite_enemy_name(&mut self, base_name: &str) -> String {
        let mut max_seen = self
            .infinite_seen_names
            .get(base_name)
            .copied()
            .unwrap_or(0);
        for e in &self.entities {
            if e.name == base_name {
                max_seen = max_seen.max(1);
            } else if let Some(rest) = e
                .name
                .strip_prefix(base_name)
                .and_then(|s| s.strip_prefix('_'))
            {
                if let Ok(n) = rest.parse::<usize>() {
                    max_seen = max_seen.max(n);
                }
            }
        }
        let next = max_seen + 1;
        self.infinite_seen_names.insert(base_name.to_string(), next);
        if next == 1 {
            base_name.to_string()
        } else {
            format!("{}_{}", base_name, next)
        }
    }

    pub fn has_enemy_retarget_oracle(&self) -> bool {
        self.aha_active
            || !self.enemy_retarget_oracle.lock().unwrap().is_empty()
            || !self.battle_event_retarget_oracle.lock().unwrap().is_empty()
            || !self.mod_add_retarget_oracle.lock().unwrap().is_empty()
    }

    pub fn pick_mod_add_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
        want_mods: &[String],
    ) -> Option<String> {
        if candidates.is_empty() || want_mods.is_empty() {
            return None;
        }
        let cur_av = self.current_av;
        let mut caster_names: Vec<String> = vec![caster_id.to_string()];
        if let Some((base, suffix)) = caster_id.rsplit_once('_') {
            if !base.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                let b = base.to_string();
                if !caster_names.contains(&b) {
                    caster_names.push(b);
                }
            }
        }
        if let Some(e) = self.get_entity(caster_id) {
            if let Some(m) = &e.master_name {
                if !m.is_empty() && !caster_names.contains(m) {
                    caster_names.push(m.clone());
                }
            }
        }
        let mut oracle = self.mod_add_retarget_oracle.lock().unwrap();
        for entry in oracle.iter_mut() {
            let (m_av, ref m_caster, ref m_owner, ref m_name, ref mut used) = *entry;
            if *used {
                continue;
            }
            if (cur_av - m_av).abs() <= 0.25
                && want_mods.iter().any(|w| w == m_name)
                && candidates.iter().any(|c| c == m_owner)
                && (m_caster.is_empty() || caster_names.iter().any(|cn| cn == m_caster))
            {
                *used = true;
                return Some(m_owner.clone());
            }
        }
        None
    }

    pub fn pick_ally_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
    ) -> Option<String> {
        if candidates.is_empty() {
            return None;
        }
        if self.aha_active && caster_id == self.aha_be_name {
            let mut cur_guard = self.aha_current_bounce.lock().unwrap();
            if let Some((side, want, is_servant)) = cur_guard.as_ref() {
                if side == "light" {
                    let want = want.clone();
                    let is_servant = *is_servant;
                    *cur_guard = None;
                    drop(cur_guard);
                    if is_servant {
                        for cand in candidates {
                            if let Some(e) = self.get_entity(cand) {
                                if !e.is_memosprite {
                                    continue;
                                }
                                if e.master_name.as_deref() == Some(want.as_str()) {
                                    return Some(cand.clone());
                                }
                            }
                            if let Some(v) = self.entity_views.iter().find(|v| v.name == *cand) {
                                if v.is_memosprite
                                    && (v.master_name.as_deref() == Some(want.as_str())
                                        || v.summoner_name.as_deref() == Some(want.as_str()))
                                {
                                    return Some(cand.clone());
                                }
                            }
                        }
                        for cand in candidates {
                            if cand == &want {
                                return Some(cand.clone());
                            }
                        }
                    } else {
                        for cand in candidates {
                            if cand == &want
                                && !self.get_entity(cand).is_some_and(|e| e.is_memosprite)
                            {
                                return Some(cand.clone());
                            }
                        }
                    }
                }
            }
        }
        if candidates.len() > 1 {
            let mut oracle = self.ally_retarget_oracle.lock().unwrap();
            if !oracle.is_empty() {
                let cur_av = self.current_av;
                let (caster_avatar_id, is_enemy_or_be) = self
                    .get_entity(caster_id)
                    .map(|e| {
                        if e.is_enemy || e.is_battle_event {
                            (0i32, true)
                        } else {
                            (e.avatar_id as i32, false)
                        }
                    })
                    .unwrap_or((0, false));
                let c_uid = self.enemy_uid_by_name.get(caster_id).copied().unwrap_or(0);
                for entry in oracle.iter_mut() {
                    let (p_av, p_cuid, p_auid, ref mut used) = *entry;
                    if *used || (cur_av - p_av).abs() > 0.25 {
                        continue;
                    }
                    let caster_ok = if caster_avatar_id > 0 {
                        p_cuid == caster_avatar_id
                    } else if is_enemy_or_be {
                        p_cuid == c_uid
                            || self.ally_retarget_enemy_uids.contains(&p_cuid)
                            || self.enemy_uid_by_name.values().any(|&v| v == p_cuid)
                    } else {
                        false
                    };
                    if !caster_ok {
                        continue;
                    }
                    for cand in candidates {
                        if self
                            .get_entity(cand)
                            .is_some_and(|e| e.avatar_id as i32 == p_auid)
                        {
                            *used = true;
                            return Some(cand.clone());
                        }
                    }
                }
            }
        }
        None
    }

    pub fn pick_random_config_oracle(&self, caster_id: &str, tlist_len: usize) -> Option<usize> {
        let caster_uid = if let Some(e) = self.get_entity(caster_id) {
            if e.is_enemy {
                self.enemy_uid_by_name.get(caster_id).copied().unwrap_or(0)
            } else {
                e.avatar_id as i32
            }
        } else {
            0
        };
        if caster_uid == 0 {
            return None;
        }
        let cur_av = self.current_av;
        let mut oracle = self.random_config_oracle.lock().unwrap();
        for entry in oracle.iter_mut() {
            let (d_av, d_uid, d_branch, ref mut used) = *entry;
            if *used {
                continue;
            }
            if d_uid == caster_uid && (cur_av - d_av).abs() <= 0.25 && d_branch < tlist_len {
                *used = true;
                return Some(d_branch);
            }
        }
        None
    }

    /// Consume a matching `random_config_oracle` draw when a `PredicateTaskList` pity branch
    /// bypasses a `RandomConfig` in the skipped branch (mirrors Python `random_config_pity_skip_cb`).
    pub fn skip_random_config_oracle(&self, caster_id: &str, matched_idx: usize) {
        let caster_uid = if let Some(e) = self.get_entity(caster_id) {
            if e.is_enemy {
                self.enemy_uid_by_name.get(caster_id).copied().unwrap_or(0)
            } else {
                e.avatar_id as i32
            }
        } else {
            0
        };
        if caster_uid == 0 {
            return;
        }
        let cur_av = self.current_av;
        let mut oracle = self.random_config_oracle.lock().unwrap();
        for entry in oracle.iter_mut() {
            let (d_av, d_uid, d_branch, ref mut used) = *entry;
            if *used {
                continue;
            }
            if d_uid == caster_uid && (cur_av - d_av).abs() <= 0.25 && d_branch == matched_idx {
                *used = true;
                return;
            }
        }
    }

    pub fn pick_enemy_retarget_oracle(
        &self,
        caster_id: &str,
        candidates: &[String],
    ) -> Option<String> {
        if candidates.is_empty() {
            return None;
        }
        if self.aha_active && caster_id == self.aha_be_name {
            let mut cur_guard = self.aha_current_bounce.lock().unwrap();
            if let Some((side, want, _)) = cur_guard.as_ref() {
                if side == "dark" {
                    let want = want.clone();
                    *cur_guard = None;
                    drop(cur_guard);
                    if candidates.iter().any(|c| c == &want) {
                        return Some(want);
                    }
                }
            }
        }
        let cur_av = self.current_av;
        let mut caster_names: Vec<String> = vec![caster_id.to_string()];
        let mut is_caster_servant = false;
        let mut is_caster_be = false;
        if let Some(e) = self.get_entity(caster_id) {
            is_caster_servant = e.is_memosprite;
            is_caster_be = e.is_battle_event;
            if let Some(m) = &e.master_name {
                if !m.is_empty() && !caster_names.contains(m) {
                    caster_names.push(m.clone());
                }
            }
        }
        if let Some(v) = self.entity_views.iter().find(|v| v.name == caster_id) {
            if let Some(s) = &v.summoner_name {
                if !s.is_empty() && !caster_names.contains(s) {
                    caster_names.push(s.clone());
                }
            }
            if let Some(m) = &v.master_name {
                if !m.is_empty() && !caster_names.contains(m) {
                    caster_names.push(m.clone());
                }
            }
        }
        {
            let mut oracle = self.enemy_retarget_oracle.lock().unwrap();
            for pass_used in [false, true] {
                for entry in oracle.iter_mut() {
                    let (p_av, ref c_name, ref v_name, servant_only, ref mut used) = *entry;
                    if *used != pass_used {
                        continue;
                    }
                    if servant_only && !is_caster_servant {
                        continue;
                    }
                    if (cur_av - p_av).abs() < 0.05
                        && caster_names.iter().any(|cn| cn == c_name)
                        && candidates.iter().any(|cand| cand == v_name)
                    {
                        if !pass_used {
                            *used = true;
                        }
                        return Some(v_name.clone());
                    }
                }
            }
        }
        if is_caster_be {
            let mut be_oracle = self.battle_event_retarget_oracle.lock().unwrap();
            for entry in be_oracle.iter_mut() {
                let (h_av, ref v_name, ref mut used) = *entry;
                if *used {
                    continue;
                }
                if (cur_av - h_av).abs() < 0.05 && candidates.iter().any(|cand| cand == v_name) {
                    *used = true;
                    return Some(v_name.clone());
                }
            }
        }
        None
    }

    fn resist_matches_mods(&self, r_flags: &[String], hint_mods: &[String], ability_name: &str) -> bool {
        if r_flags.is_empty() {
            return true;
        }
        let base_ab = ability_name.split(':').next().unwrap_or(ability_name);
        for mn in hint_mods {
            if let Some(mdef) = self.bundle.lookup_modifier(mn, base_ab) {
                if !mdef.behavior_flags.is_empty() {
                    let r_sub_m = r_flags.iter().all(|f| mdef.behavior_flags.contains(f));
                    let m_sub_r = mdef.behavior_flags.iter().all(|f| r_flags.iter().any(|rf| rf == f));
                    if r_sub_m || m_sub_r {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn consume_v2_mod_outcome(
        &self,
        caster_id: &str,
        target_id: &str,
        hint_mods: &[String],
        ability_name: &str,
    ) -> bool {
        let cur_av = self.current_av;
        let mut tl = self.v2_modifier_timeline.lock().unwrap();
        if !tl.is_empty() {
            for entry in tl.iter_mut() {
                let (m_av, is_resist, ref m_caster, ref m_owner, ref m_name, _m_layer, ref m_flags, ref mut used) = *entry;
                if *used || (m_av - cur_av).abs() > 0.25 || m_owner != target_id {
                    continue;
                }
                if !m_caster.is_empty() && !caster_id.is_empty() && m_caster != caster_id {
                    continue;
                }
                if !is_resist && hint_mods.iter().any(|h| h == m_name) {
                    *used = true;
                    return true;
                }
                if is_resist && self.resist_matches_mods(m_flags, hint_mods, ability_name) {
                    *used = true;
                    return false;
                }
            }
            return false;
        }
        false
    }

    fn consume_v2_mod_applied(&self, caster_id: &str, owner_id: &str, mod_name: &str) {
        let cur_av = self.current_av;
        let mut tl = self.v2_modifier_timeline.lock().unwrap();
        for entry in tl.iter_mut() {
            let (m_av, is_resist, ref m_caster, ref m_owner, ref m_name, _m_layer, ref _flags, ref mut used) = *entry;
            if *used || is_resist {
                continue;
            }
            if (m_av - cur_av).abs() <= 0.25
                && m_owner == owner_id
                && m_name == mod_name
                && (m_caster.is_empty() || caster_id.is_empty() || m_caster == caster_id)
            {
                *used = true;
                return;
            }
        }
    }

    fn peek_v2_mod_layer_bonus(
        &self,
        caster_id: &str,
        target_id: &str,
        mod_names: &[String],
        key_hash: i32,
        ctx: &ExecutionContext,
    ) -> Option<bool> {
        if target_id.is_empty() || mod_names.is_empty() {
            return None;
        }
        let cur_av = self.current_av;
        let tl = self.v2_modifier_timeline.lock().unwrap();
        if tl.is_empty() {
            return None;
        }
        for entry in tl.iter() {
            let (m_av, is_resist, ref m_caster, ref m_owner, ref m_name, m_layer, ref m_flags, used) = *entry;
            if used || (m_av - cur_av).abs() > 0.25 || m_owner != target_id {
                continue;
            }
            if !m_caster.is_empty() && !caster_id.is_empty() && m_caster != caster_id {
                continue;
            }
            if !is_resist && mod_names.iter().any(|h| h == m_name) {
                if m_layer <= 0 {
                    return None;
                }
                let cur_planned_add = self.resolve_hash_value(key_hash, ctx).round() as i32;
                let cur_mod_layer: i32 = self
                    .modifier_engine
                    .get_owner_modifier_uids(target_id, Some(m_name))
                    .iter()
                    .filter_map(|&uid| self.modifier_engine.get_modifier(uid))
                    .map(|m| m.layer)
                    .sum();
                return Some(cur_planned_add < (m_layer - cur_mod_layer));
            }
            if is_resist && self.resist_matches_mods(m_flags, mod_names, &ctx.ability_name) {
                return Some(false);
            }
        }
        None
    }

    fn pred_has_random_chance(pred: Option<&Value>) -> bool {
        let Some(Value::Object(map)) = pred else {
            return false;
        };
        let pt = map.get("$type").and_then(Value::as_str).unwrap_or("");
        if pt == "RPG.GameCore.ByRandomChance" {
            return true;
        }
        if let Some(Value::Array(list)) = map.get("PredicateList") {
            return list.iter().any(|p| Self::pred_has_random_chance(Some(p)));
        }
        if let Some(sub) = map.get("Predicate") {
            return Self::pred_has_random_chance(Some(sub));
        }
        false
    }

    fn find_random_chance_written_dyn_hashes(node: &Value, out: &mut Vec<i32>) {
        match node {
            Value::Array(arr) => {
                for item in arr {
                    Self::find_random_chance_written_dyn_hashes(item, out);
                }
            }
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.PredicateTaskList")
                    && Self::pred_has_random_chance(map.get("Predicate"))
                {
                    if let Some(Value::Array(succ)) = map.get("SuccessTaskList") {
                        for sub in succ {
                            if let Some(sm) = sub.as_object() {
                                let st = sm.get("$type").and_then(Value::as_str).unwrap_or("");
                                if st == "RPG.GameCore.SetDynamicValue" || st == "RPG.GameCore.SetDynamicValueByAddValue" {
                                    let dk = sm.get("DynamicKey").and_then(|v| {
                                        v.as_str().or_else(|| v.get("Value").and_then(Value::as_str))
                                    });
                                    if let Some(dk) = dk {
                                        if !dk.is_empty() {
                                            let kh = dotnet_hash(dk);
                                            if !out.contains(&kh) {
                                                out.push(kh);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for key in ["TaskList", "SuccessTaskList", "FailedTaskList", "DefaultTaskList", "CaseTaskList", "CaseList"] {
                    if let Some(sub) = map.get(key) {
                        Self::find_random_chance_written_dyn_hashes(sub, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn find_layer_add_mods_for_hash(tasks: &[Value], key_hash: i32, out: &mut Vec<String>) {
        fn walk(cur: &Value, key_hash: i32, out: &mut Vec<String>) {
            match cur {
                Value::Array(arr) => {
                    for it in arr {
                        walk(it, key_hash, out);
                    }
                }
                Value::Object(map) => {
                    if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AddModifier") {
                        if let Some(dyn_hashes) = map
                            .get("LayerAddWhenStack")
                            .and_then(|l| l.get("PostfixExpr"))
                            .and_then(|p| p.get("DynamicHashes"))
                            .and_then(Value::as_array)
                        {
                            let has_kh = dyn_hashes.iter().any(|h| h.as_i64().map(|v| v as i32) == Some(key_hash));
                            if has_kh {
                                let mname = map.get("ModifierName").and_then(|mv| {
                                    mv.as_str().or_else(|| mv.get("Value").and_then(Value::as_str))
                                });
                                if let Some(mname) = mname {
                                    if !mname.is_empty() && !out.iter().any(|x| x == mname) {
                                        out.push(mname.to_string());
                                    }
                                }
                            }
                        }
                    }
                    for key in ["TaskList", "SuccessTaskList", "FailedTaskList", "CaseTaskList", "CaseList", "DefaultTaskList"] {
                        if let Some(sub) = map.get(key) {
                            walk(sub, key_hash, out);
                        }
                    }
                }
                _ => {}
            }
        }
        for t in tasks {
            walk(t, key_hash, out);
        }
    }

    pub fn check_v2_modifier_oracle(
        &mut self,
        caster_id: &str,
        target_id: &str,
        mod_name: &str,
    ) -> bool {
        if !self.v2_modifier_timeline.lock().unwrap().is_empty() {
            let hit = self.consume_v2_mod_outcome(caster_id, target_id, &[mod_name.to_string()], "");
            if hit {
                let cur_av = self.current_av;
                for entry in self.v2_modifier_oracle_events.iter_mut() {
                    let (m_av, ref m_caster, ref m_owner, ref m_name, ref mut used) = *entry;
                    if !*used
                        && (m_av - cur_av).abs() <= 0.25
                        && m_owner == target_id
                        && m_name == mod_name
                        && (m_caster.is_empty() || caster_id.is_empty() || m_caster == caster_id)
                    {
                        *used = true;
                        break;
                    }
                }
            }
            return hit;
        }
        let cur_av = self.current_av;
        for entry in self.v2_modifier_oracle_events.iter_mut() {
            let (m_av, ref m_caster, ref m_owner, ref m_name, ref mut used) = *entry;
            if *used {
                continue;
            }
            if (m_av - cur_av).abs() <= 0.25
                && m_owner == target_id
                && m_name == mod_name
                && (m_caster.is_empty() || caster_id.is_empty() || m_caster == caster_id)
            {
                *used = true;
                return true;
            }
        }
        false
    }

    fn collect_task_modifier_names(node: &Value, out: &mut Vec<String>) {
        match node {
            Value::Array(arr) => {
                for item in arr {
                    Self::collect_task_modifier_names(item, out);
                }
            }
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AddModifier") {
                    let mname = map.get("ModifierName").and_then(|mv| {
                        mv.as_str()
                            .or_else(|| mv.get("Value").and_then(Value::as_str))
                    });
                    if let Some(mname) = mname {
                        if !mname.is_empty() && !out.iter().any(|x| x == mname) {
                            out.push(mname.to_string());
                        }
                    }
                }
                for key in [
                    "TaskList",
                    "SuccessTaskList",
                    "FailedTaskList",
                    "OnHit",
                    "OnProjectileHit",
                    "ProjectileOnHitList",
                    "CaseTaskList",
                ] {
                    if let Some(sub) = map.get(key) {
                        Self::collect_task_modifier_names(sub, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn task_has_modify_action_delay(node: &Value) -> bool {
        match node {
            Value::Array(arr) => arr.iter().any(Self::task_has_modify_action_delay),
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay") {
                    return true;
                }
                for key in [
                    "TaskList",
                    "SuccessTaskList",
                    "FailedTaskList",
                    "OnHit",
                    "OnProjectileHit",
                    "ProjectileOnHitList",
                    "CaseTaskList",
                    "Task",
                ] {
                    if let Some(sub) = map.get(key) {
                        if Self::task_has_modify_action_delay(sub) {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn pick_v2_random_config_branch(&self, ctx: &ExecutionContext, tlist: &[Value]) -> Option<usize> {
        if !self.v2_modifier_oracle_enabled || tlist.len() < 2 {
            return None;
        }
        let mut bsets: Vec<Vec<String>> = Vec::with_capacity(tlist.len());
        let mut non_empty_sets: Vec<Vec<String>> = Vec::new();
        for branch in tlist {
            let mut mods = Vec::new();
            Self::collect_task_modifier_names(branch, &mut mods);
            if !mods.is_empty() {
                let mut sorted = mods.clone();
                sorted.sort();
                if !non_empty_sets.iter().any(|s| s == &sorted) {
                    non_empty_sets.push(sorted);
                }
            }
            bsets.push(mods);
        }
        let non_empty_count = bsets.iter().filter(|s| !s.is_empty()).count();
        if non_empty_count < 2 || non_empty_sets.len() < 2 {
            return None;
        }
        let mut owner_of_mod: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
        for (bi, mods) in bsets.iter().enumerate() {
            for mn in mods {
                owner_of_mod.entry(mn.as_str()).or_default().push(bi);
            }
        }
        let target_id = ctx
            .param_entity_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| ctx.modifier_owner_id.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| ctx.ability_target_ids.first().map(|s| s.as_str()))
            .unwrap_or("");
        let caster_id = ctx.caster_id.as_str();
        let cur_av = self.current_av;
        let mut fallback_branch: Option<usize> = None;
        let tl = self.v2_modifier_timeline.lock().unwrap();
        if !tl.is_empty() {
            for (m_av, is_resist, m_caster, m_owner, m_name, _m_layer, m_flags, used) in tl.iter() {
                if *used || (m_av - cur_av).abs() > 0.25 {
                    continue;
                }
                if !target_id.is_empty() && m_owner != target_id {
                    continue;
                }
                if !caster_id.is_empty() && !m_caster.is_empty() && m_caster != caster_id {
                    continue;
                }
                if !is_resist {
                    if let Some(branches) = owner_of_mod.get(m_name.as_str()) {
                        if branches.len() == 1 {
                            return Some(branches[0]);
                        }
                        if fallback_branch.is_none() {
                            fallback_branch = Some(branches[0]);
                        }
                    }
                } else if fallback_branch.is_none() {
                    let res_branches: Vec<usize> = bsets
                        .iter()
                        .enumerate()
                        .filter(|(_, bm)| !bm.is_empty() && self.resist_matches_mods(m_flags, bm, &ctx.ability_name))
                        .map(|(bi, _)| bi)
                        .collect();
                    if res_branches.len() == 1 {
                        fallback_branch = Some(res_branches[0]);
                    }
                }
            }
            if fallback_branch.is_some() {
                return fallback_branch;
            }
            if !caster_id.is_empty() {
                for (m_av, is_resist, m_caster, _m_owner, m_name, _m_layer, m_flags, used) in tl.iter() {
                    if *used || (m_av - cur_av).abs() > 0.25 {
                        continue;
                    }
                    if m_caster != caster_id {
                        continue;
                    }
                    if !is_resist {
                        if let Some(branches) = owner_of_mod.get(m_name.as_str()) {
                            if branches.len() == 1 {
                                return Some(branches[0]);
                            }
                            if fallback_branch.is_none() {
                                fallback_branch = Some(branches[0]);
                            }
                        }
                    } else if fallback_branch.is_none() {
                        let res_branches: Vec<usize> = bsets
                            .iter()
                            .enumerate()
                            .filter(|(_, bm)| !bm.is_empty() && self.resist_matches_mods(m_flags, bm, &ctx.ability_name))
                            .map(|(bi, _)| bi)
                            .collect();
                        if res_branches.len() == 1 {
                            fallback_branch = Some(res_branches[0]);
                        }
                    }
                }
                if fallback_branch.is_some() {
                    return fallback_branch;
                }
            }
        } else {
            drop(tl);
            for (m_av, m_caster, m_owner, m_name, used) in &self.v2_modifier_oracle_events {
                if *used || (m_av - cur_av).abs() > 0.25 {
                    continue;
                }
                if !target_id.is_empty() && m_owner != target_id {
                    continue;
                }
                if !caster_id.is_empty() && !m_caster.is_empty() && m_caster != caster_id {
                    continue;
                }
                if let Some(branches) = owner_of_mod.get(m_name.as_str()) {
                    if branches.len() == 1 {
                        return Some(branches[0]);
                    }
                    if fallback_branch.is_none() {
                        fallback_branch = Some(branches[0]);
                    }
                }
            }
            if fallback_branch.is_some() {
                return fallback_branch;
            }
        }
        let base_ab = ctx.ability_name.split(':').next().unwrap_or(&ctx.ability_name);
        let is_observable: Vec<bool> = bsets
            .iter()
            .map(|mods| {
                mods.iter().any(|mn| {
                    self.bundle
                        .lookup_modifier(mn, base_ab)
                        .map(|mdef| !mdef.behavior_flags.is_empty())
                        .unwrap_or(false)
                })
            })
            .collect();
        let candidates: Vec<usize> = (0..tlist.len())
            .filter(|&bi| !is_observable[bi])
            .collect();
        if is_observable.iter().any(|&obs| obs) {
            if candidates.len() == 1 {
                return Some(candidates[0]);
            }
            if candidates.len() >= 2 {
                let branch_has_delay: Vec<bool> = tlist
                    .iter()
                    .map(Self::task_has_modify_action_delay)
                    .collect();
                let delay_cands: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|&bi| branch_has_delay[bi])
                    .collect();
                let non_delay_cands: Vec<usize> = candidates
                    .iter()
                    .copied()
                    .filter(|&bi| !branch_has_delay[bi])
                    .collect();
                if !delay_cands.is_empty() && !non_delay_cands.is_empty() {
                    let has_adv = self
                        .v2_enemy_advance_avs
                        .iter()
                        .any(|a_av| (a_av - cur_av).abs() <= 0.25);
                    if has_adv && delay_cands.len() == 1 {
                        return Some(delay_cands[0]);
                    }
                    if !has_adv && non_delay_cands.len() == 1 {
                        return Some(non_delay_cands[0]);
                    }
                }
            }
        }
        None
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
        self.sync_views();
    }

    pub fn dispatch_listen_bp_change(&mut self, actor_id: &str, delta: i32) -> Result<(), String> {
        if delta != 0 {
            let mut bp_ctx = ExecutionContext::new(actor_id.to_string(), String::new());
            bp_ctx.param_entity_id = Some(actor_id.to_string());
            bp_ctx.change_value = delta as f64;
            self.dispatch_event("OnListenBpChange", None, &mut bp_ctx)?;
        }
        Ok(())
    }

    pub fn get_entity(&self, name: &str) -> Option<&Entity> {
        self.entities.iter().find(|e| e.name == name)
    }

    pub fn get_entity_mut(&mut self, name: &str) -> Option<&mut Entity> {
        self.entities.iter_mut().find(|e| e.name == name)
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

    /// Synchronize lightweight `TargetEntityView` snapshots used by `TargetWorld` & `PredicateWorld`.
    pub fn sync_views(&mut self) {
        let count = self.entities.len();
        let mut views = Vec::with_capacity(count);
        for idx in 0..count {
            let (
                name,
                is_enemy,
                is_stage_controller,
                have_action_delay,
                base_spd,
                white_spd,
                base_hp,
                white_hp,
            ) = {
                let e = &self.entities[idx];
                (
                    e.name.clone(),
                    e.is_enemy,
                    e.is_stage_controller,
                    e.have_action_delay,
                    e.base_speed,
                    e.base_white_speed,
                    e.base_max_hp,
                    e.base_white_hp,
                )
            };
            let cur_spd = if is_stage_controller
                || !have_action_delay
                || self
                    .modifier_engine
                    .has_behavior_flag(&name, "MuteSpeed", None)
            {
                0.0
            } else {
                let vm_spd = self.modifier_engine.get_stat_sums(
                    &name,
                    StatType::Speed,
                    false,
                    None,
                    is_enemy,
                );
                self.status_mgr.calculate_stat(
                    &name,
                    base_spd,
                    StatType::Speed,
                    white_spd,
                    StatusTagMask::NONE,
                    None,
                    true,
                    vm_spd,
                )
            };
            let vm_hp = self.modifier_engine.get_stat_sums(
                &name,
                StatType::MaxHpPercent,
                false,
                None,
                is_enemy,
            );
            let cur_max_hp = self.status_mgr.calculate_stat(
                &name,
                base_hp,
                StatType::MaxHpPercent,
                white_hp,
                StatusTagMask::NONE,
                None,
                true,
                vm_hp,
            );
            let e = &self.entities[idx];
            let mid = if e.monster_id > 0 {
                e.monster_id
            } else if e.is_enemy {
                e.avatar_id as i32
            } else {
                0
            };
            views.push(TargetEntityView {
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
                remaining_av: e.remaining_av(cur_spd),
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
            });
        }
        self.entity_views = views;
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

    pub fn read_property(&self, entity_name: &str, prop_name: &str) -> f64 {
        if prop_name == "AdditionalBP" {
            return self.entity_boost_points.get(entity_name).copied().unwrap_or(0.0);
        }
        if prop_name == "Shield" && entity_name == "__LIGHT_TEAM__" {
            return self
                .modifier_engine
                .get_owner_modifier_uids("__LIGHT_TEAM__", None)
                .into_iter()
                .filter_map(|uid| {
                    let m = self.modifier_engine.get_modifier(uid)?;
                    if m.destroyed || m.shield_value <= 0.0 {
                        None
                    } else {
                        Some(m.shield_value)
                    }
                })
                .fold(0.0_f64, f64::max);
        }
        let Some(idx) = self.entities.iter().position(|e| e.name == entity_name) else {
            return 0.0;
        };
        match prop_name {
            "Shield" => self.entities[idx].shield,
            "CurrentHP" => self.entities[idx].current_hp,
            "NegativeHP" => self.entities[idx].negative_hp,
            "MaxHP" => self.calculate_entity_stat_ref(entity_name, StatType::MaxHpPercent, false, None),
            "BaseHP" => {
                let e = &self.entities[idx];
                if e.base_white_hp > 0.0 { e.base_white_hp } else { e.base_max_hp }
            }
            "HPRatio" => {
                let max_hp = self.calculate_entity_stat_ref(entity_name, StatType::MaxHpPercent, false, None);
                if max_hp > 0.0 { self.entities[idx].current_hp / max_hp } else { 1.0 }
            }
            "Attack" | "AttackDelta" | "AttackAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::AtkBase, false, None)
            }
            "BaseAttack" => {
                let e = &self.entities[idx];
                if e.base_white_atk > 0.0 { e.base_white_atk } else { e.base_atk }
            }
            "Defence" | "DefenceDelta" | "DefenceAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Def, false, None)
            }
            "BaseDefence" => {
                let e = &self.entities[idx];
                if e.base_white_def > 0.0 { e.base_white_def } else { e.base_def }
            }
            "Speed" => self.calculate_entity_stat_ref(entity_name, StatType::Speed, false, None),
            "BaseSpeed" => {
                let e = &self.entities[idx];
                if e.base_white_speed > 0.0 { e.base_white_speed } else { e.base_speed }
            }
            "CriticalChanceBase" | "CriticalChance" => {
                self.calculate_entity_stat_ref(entity_name, StatType::CritRate, false, None)
            }
            "CriticalDamageBase" | "CriticalDamage" => {
                self.calculate_entity_stat_ref(entity_name, StatType::CritDmg, false, None)
            }
            "AllDamageTypeAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::DmgBoost, false, None)
            }
            "BreakDamageAddedRatioBase" => {
                let mut val = self.calculate_entity_stat_ref(entity_name, StatType::BreakEffect, true, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.as_deref() {
                        val = val.max(self.calculate_entity_stat_ref(master, StatType::BreakEffect, true, None));
                    }
                }
                val
            }
            "BreakDamageAddedRatio" => {
                let mut val = self.calculate_entity_stat_ref(entity_name, StatType::BreakEffect, false, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.as_deref() {
                        val = val.max(self.calculate_entity_stat_ref(master, StatType::BreakEffect, false, None));
                    }
                }
                val
            }
            "HealRatioBase" => self.calculate_entity_stat_ref(entity_name, StatType::OutgoingHealing, false, None),
            "StatusProbabilityBase" | "StatusProbability" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Ehr, false, None)
            }
            "StatusResistanceBase" | "StatusResistance" => {
                self.calculate_entity_stat_ref(entity_name, StatType::EffectRes, false, None)
            }
            "SPRatioBase" => self.calculate_entity_stat_ref(entity_name, StatType::Err, false, None),
            "StanceBreakAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::BreakEfficiency, false, None)
            }
            "Level" => self.entities[idx].level as f64,
            "ElationDamageAddedRatioBase" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Elation, true, None)
            }
            "ElationDamageAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Elation, false, None)
            }
            "ElationDamageExtraAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::ElationExtra, false, None)
            }
            "CurrentSP" | "CurrentSpecialSP" => self.entities[idx].energy,
            "MaxSP" | "MaxSpecialSP" => self.entities[idx].max_energy,
            "CurExtraSpecialSP" => self.entities[idx].extra_special_sp,
            "MaxExtraSpecialSP" => self
                .modifier_engine
                .get_modifier_property_sum(entity_name, "MaxExtraSpecialSP"),
            "SPRatio" => {
                let e = &self.entities[idx];
                if e.max_energy > 0.0 { e.energy / e.max_energy } else { 0.0 }
            }
            "CurrentStance" => {
                let cur_t = self.entities[idx].current_toughness;
                if cur_t <= 0.0 && self.entities[idx].red_stance_active {
                    self.entities[idx].current_red_stance
                } else {
                    cur_t
                }
            }
            "MaxStance" => self.entities[idx].max_toughness,
            "ActionDelay" => {
                let spd = self.calculate_entity_stat_ref(entity_name, StatType::Speed, false, None);
                self.entities[idx].remaining_av(spd) / 10.0
            }
            "RallyHP" => self
                .modifier_engine
                .get_owner_modifier_uids(entity_name, None)
                .into_iter()
                .filter_map(|uid| self.modifier_engine.get_modifier(uid))
                .filter(|m| !m.stats_detached)
                .map(|m| m.properties.get("RallyHP").copied().unwrap_or(0.0))
                .sum(),
            _ => {
                if let Some(base_prop) = convert_property_pair(prop_name) {
                    self.modifier_engine
                        .sum_convert_property(entity_name, prop_name, base_prop)
                } else {
                    self.modifier_engine
                        .get_modifier_property_sum(entity_name, prop_name)
                }
            }
        }
    }

    pub fn read_property_mut(&mut self, entity_name: &str, prop_name: &str) -> f64 {
        if prop_name == "Shield" && entity_name == "__LIGHT_TEAM__" {
            return self
                .modifier_engine
                .get_owner_modifier_uids("__LIGHT_TEAM__", None)
                .into_iter()
                .filter_map(|uid| {
                    let m = self.modifier_engine.get_modifier(uid)?;
                    if m.destroyed || m.shield_value <= 0.0 {
                        None
                    } else {
                        Some(m.shield_value)
                    }
                })
                .fold(0.0_f64, f64::max);
        }
        let Some(idx) = self.entities.iter().position(|e| e.name == entity_name) else {
            return 0.0;
        };
        match prop_name {
            "Shield" => self.entities[idx].shield,
            "CurrentHP" => self.entities[idx].current_hp,
            "NegativeHP" => self.entities[idx].negative_hp,
            "MaxHP" => self.calculate_entity_stat(entity_name, StatType::MaxHpPercent, false, None),
            "BaseHP" => {
                let e = &self.entities[idx];
                if e.base_white_hp > 0.0 { e.base_white_hp } else { e.base_max_hp }
            }
            "HPRatio" => {
                let max_hp =
                    self.calculate_entity_stat(entity_name, StatType::MaxHpPercent, false, None);
                if max_hp > 0.0 {
                    self.entities[idx].current_hp / max_hp
                } else {
                    1.0
                }
            }
            "Attack" | "AttackDelta" | "AttackAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::AtkBase, false, None)
            }
            "BaseAttack" => {
                let e = &self.entities[idx];
                if e.base_white_atk > 0.0 { e.base_white_atk } else { e.base_atk }
            }
            "Defence" | "DefenceDelta" | "DefenceAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::Def, false, None)
            }
            "BaseDefence" => {
                let e = &self.entities[idx];
                if e.base_white_def > 0.0 { e.base_white_def } else { e.base_def }
            }
            "Speed" => self.calculate_entity_stat(entity_name, StatType::Speed, false, None),
            "BaseSpeed" => {
                let e = &self.entities[idx];
                if e.base_white_speed > 0.0 { e.base_white_speed } else { e.base_speed }
            }
            "CriticalChanceBase" | "CriticalChance" => {
                self.calculate_entity_stat(entity_name, StatType::CritRate, false, None)
            }
            "CriticalDamageBase" | "CriticalDamage" => {
                self.calculate_entity_stat(entity_name, StatType::CritDmg, false, None)
            }
            "AllDamageTypeAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::DmgBoost, false, None)
            }
            "BreakDamageAddedRatioBase" => {
                let mut val = self.calculate_entity_stat(entity_name, StatType::BreakEffect, true, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.clone() {
                        val = val.max(self.calculate_entity_stat(&master, StatType::BreakEffect, true, None));
                    }
                }
                val
            }
            "BreakDamageAddedRatio" => {
                let mut val = self.calculate_entity_stat(entity_name, StatType::BreakEffect, false, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.clone() {
                        val = val.max(self.calculate_entity_stat(&master, StatType::BreakEffect, false, None));
                    }
                }
                val
            }
            "HealRatioBase" => {
                self.calculate_entity_stat(entity_name, StatType::OutgoingHealing, false, None)
            }
            "StatusProbabilityBase" | "StatusProbability" => {
                self.calculate_entity_stat(entity_name, StatType::Ehr, false, None)
            }
            "StatusResistanceBase" | "StatusResistance" => {
                self.calculate_entity_stat(entity_name, StatType::EffectRes, false, None)
            }
            "SPRatioBase" => {
                self.calculate_entity_stat(entity_name, StatType::Err, false, None)
            }
            "StanceBreakAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::BreakEfficiency, false, None)
            }
            "Level" => self.entities[idx].level as f64,
            "ElationDamageAddedRatioBase" => {
                self.calculate_entity_stat(entity_name, StatType::Elation, true, None)
            }
            "ElationDamageAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::Elation, false, None)
            }
            "ElationDamageExtraAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::ElationExtra, false, None)
            }
            "CurrentSP" | "CurrentSpecialSP" => self.entities[idx].energy,
            "MaxSP" | "MaxSpecialSP" => self.entities[idx].max_energy,
            "CurExtraSpecialSP" => self.entities[idx].extra_special_sp,
            "MaxExtraSpecialSP" => self
                .modifier_engine
                .get_modifier_property_sum(entity_name, "MaxExtraSpecialSP"),
            "SPRatio" => {
                let e = &self.entities[idx];
                if e.max_energy > 0.0 { e.energy / e.max_energy } else { 0.0 }
            }
            "CurrentStance" => {
                let cur_t = self.entities[idx].current_toughness;
                if cur_t <= 0.0 && self.entities[idx].red_stance_active {
                    self.entities[idx].current_red_stance
                } else {
                    cur_t
                }
            }
            "MaxStance" => self.entities[idx].max_toughness,
            "ActionDelay" => {
                let spd = self.calculate_entity_stat(entity_name, StatType::Speed, false, None);
                self.entities[idx].remaining_av(spd) / 10.0
            }
            "AdditionalBP" => self.entity_boost_points.get(entity_name).copied().unwrap_or(0.0),
            "RallyHP" => self
                .modifier_engine
                .get_owner_modifier_uids(entity_name, None)
                .into_iter()
                .filter_map(|uid| self.modifier_engine.get_modifier(uid))
                .filter(|m| !m.stats_detached)
                .map(|m| m.properties.get("RallyHP").copied().unwrap_or(0.0))
                .sum(),
            _ => {
                if let Some(base_prop) = convert_property_pair(prop_name) {
                    self.modifier_engine
                        .sum_convert_property(entity_name, prop_name, base_prop)
                } else {
                    self.modifier_engine
                        .get_modifier_property_sum(entity_name, prop_name)
                }
            }
        }
    }

    pub fn resolve_hash_value(&self, key_hash: i32, ctx: &ExecutionContext) -> f64 {
        if let Some(td) = &ctx.template_dynamics {
            if let Some(&v) = td.get(&key_hash) {
                return v;
            }
        }
        if let Some(&v) = ctx.local_dynamics.get(&key_hash) {
            return v;
        }
        let mut mod_caster: Option<&str> = None;
        let mut mod_ability: Option<&str> = None;
        if let Some(uid) = ctx.modifier_uid {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                if let Some(bv) = m.resolve_bound_value(key_hash) {
                    return bv;
                }
                if let Some(&v) = m.dynamic_values.get(&key_hash) {
                    return v;
                }
                mod_caster = Some(m.caster_id.as_str());
                if !m.ability_name.is_empty() {
                    mod_ability = Some(m.ability_name.as_str());
                }
            }
        }
        let eff_ab = if !ctx.ability_name.is_empty() {
            ctx.ability_name.as_str()
        } else {
            mod_ability.unwrap_or("")
        };
        if !eff_ab.is_empty() {
            if let Some(oid) = &ctx.modifier_owner_id {
                if let Some(&v) = self.equip_dynamics.get(&(oid.clone(), eff_ab.to_string(), key_hash)) {
                    return v;
                }
            }
            if let Some(&v) = self.equip_dynamics.get(&(ctx.caster_id.clone(), eff_ab.to_string(), key_hash)) {
                return v;
            }
            if let Some(mc) = mod_caster {
                if let Some(&v) = self.equip_dynamics.get(&(mc.to_string(), eff_ab.to_string(), key_hash)) {
                    return v;
                }
            }
            if let Some(master) = self.get_entity(&ctx.caster_id).and_then(|e| e.master_name.as_deref()) {
                if let Some(&v) = self.equip_dynamics.get(&(master.to_string(), eff_ab.to_string(), key_hash)) {
                    return v;
                }
            }
        }
        if let Some(oid) = &ctx.modifier_owner_id {
            if let Some(&v) = self.entity_dynamics.get(&(oid.clone(), key_hash)) {
                return v;
            }
        }
        if let Some(&v) = self.entity_dynamics.get(&(ctx.caster_id.clone(), key_hash)) {
            return v;
        }
        if let Some(mc) = mod_caster {
            if let Some(&v) = self.entity_dynamics.get(&(mc.to_string(), key_hash)) {
                return v;
            }
        }
        if let Some(master) = self.get_entity(&ctx.caster_id).and_then(|e| e.master_name.as_deref()) {
            if let Some(&v) = self.entity_dynamics.get(&(master.to_string(), key_hash)) {
                return v;
            }
        }
        if let Some(&v) = self.entity_dynamics.get(&("__LEVEL__".to_string(), key_hash)) {
            return v;
        }
        match key_hash {
            -1411713971 => ctx.change_value,
            -1309888788 => {
                let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                self.entity_views
                    .iter()
                    .find(|v| v.name == oid)
                    .map(|v| v.max_hp)
                    .or_else(|| self.get_entity(oid).map(|e| e.base_max_hp))
                    .unwrap_or(0.0)
            }
            -1000084691 => {
                let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                self.get_entity(oid).map(|e| e.current_hp).unwrap_or(0.0)
            }
            _ => 0.0,
        }
    }

    pub fn eval_dynamic_value(&self, spec: Option<&Value>, ctx: &ExecutionContext, default: f64) -> f64 {
        let Some(v) = spec else {
            return default;
        };
        match v {
            Value::Null => default,
            Value::Number(n) => n.as_f64().unwrap_or(default),
            Value::Bool(b) => if *b { 1.0 } else { 0.0 },
            Value::String(s) => s.parse::<f64>().unwrap_or(default),
            Value::Object(map) => {
                let is_dyn = map.get("IsDynamic").and_then(Value::as_bool).unwrap_or(false);
                if is_dyn {
                    if let Some(pe_val) = map.get("PostfixExpr") {
                        if let Ok(pe) = parse_postfix_expr(pe_val) {
                            return eval_compiled_expr(&pe, &mut |h| self.resolve_hash_value(h, ctx))
                                .unwrap_or(default);
                        }
                    }
                    if let Some(dk) = map.get("DynamicKey") {
                        if let Some(h) = parse_hash_from_value(dk) {
                            return self.resolve_hash_value(h, ctx);
                        }
                    }
                }
                let parsed = DynamicFloatSpec::from_json(v, default);
                parsed.eval(|h| self.resolve_hash_value(h, ctx), default)
            }
            _ => default,
        }
    }

    /// Execute a compiled `ConfigAbility` (`OnAdd` / `OnStart`) by name.
    pub fn execute_ability(
        &mut self,
        ability_name: &str,
        mut ctx: ExecutionContext,
        phase: &str,
    ) -> Result<(), String> {
        ctx.ability_name = ability_name.to_string();
        let (on_add_tasks, on_start_tasks, on_insert_abort_tasks, use_skill_targets, def_dyns) = {
            let Some(ab) = self.bundle.abilities.get(ability_name) else {
                return Ok(());
            };
            (
                ab.on_add.clone(),
                ab.on_start.clone(),
                ab.on_insert_abort.clone(),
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
        let add_key = (ctx.caster_id.clone(), ability_name.to_string());
        let res = if phase == "OnAdd" {
            if !on_add_tasks.is_empty() && self.added_abilities.insert(add_key) {
                self.execute_tasks(&on_add_tasks, &mut ctx)
            } else {
                Ok(())
            }
        } else if phase == "OnInsertAbort" {
            if !on_insert_abort_tasks.is_empty() {
                self.execute_tasks(&on_insert_abort_tasks, &mut ctx)
            } else {
                Ok(())
            }
        } else {
            let r1 = if !on_add_tasks.is_empty() && self.added_abilities.insert(add_key) {
                self.execute_tasks(&on_add_tasks, &mut ctx)
            } else {
                Ok(())
            };
            if r1.is_ok() && !on_start_tasks.is_empty() {
                self.execute_tasks(&on_start_tasks, &mut ctx)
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
            let mut laa_ctx = after_ctx.clone();
            laa_ctx.param_entity_id = Some(pending.attacker_id.clone());
            res = self.dispatch_event("OnListenAfterAttack", None, &mut laa_ctx);
        }
        for tid in &pending.target_ids {
            if res.is_err() {
                break;
            }
            let mut aba_ctx = after_ctx.clone();
            aba_ctx.param_entity_id = Some(pending.attacker_id.clone());
            res = self.dispatch_event("OnAfterBeingAttacked", Some(tid), &mut aba_ctx);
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
            let mut abae_ctx = after_ctx.clone();
            abae_ctx.param_entity_id = Some(pending.attacker_id.clone());
            res = self.dispatch_event("OnAfterBeingAttackedEnd", Some(tid), &mut abae_ctx);
        }
        if res.is_ok() {
            let mut laae_ctx = after_ctx.clone();
            laae_ctx.param_entity_id = Some(pending.attacker_id.clone());
            res = self.dispatch_event("OnListenAfterAttackEnd", None, &mut laae_ctx);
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

    fn trigger_or_defer_limbo(&mut self, owner_id: &str, killer_id: &str) -> Result<(), String> {
        if self.attack_scope_depth > 0 || self.in_after_attack || self.merged_attack_scope_active {
            if !self
                .pending_limbo_after_dying
                .iter()
                .any(|(tid, _)| tid == owner_id)
            {
                self.pending_limbo_after_dying
                    .push((owner_id.to_string(), killer_id.to_string()));
            }
            return Ok(());
        }
        self.dispatch_limbo_wait_heal(owner_id, killer_id)
    }

    fn dispatch_limbo_wait_heal(&mut self, owner_id: &str, killer_id: &str) -> Result<(), String> {
        // Keep e.vm_limbo_pending = true while OnLimboWaitHeal executes so SetMonsterPhase
        // sees was_limbo_before == true and AliveOnly=true modifiers added during
        // OnEndBreak/OnListenEndBreak/OnMonsterPhaseChanged respect pre-heal limbo
        // (matching official Monster_ChangePhase and Python stage_director.py).
        let prev_include = self.include_phase_limbo;
        self.include_phase_limbo = true;
        let mut limbo_ctx = ExecutionContext::new(owner_id, "");
        if !killer_id.is_empty() {
            limbo_ctx.param_entity_id = Some(killer_id.to_string());
        }
        let res = self.dispatch_event("OnLimboWaitHeal", Some(owner_id), &mut limbo_ctx);
        self.include_phase_limbo = prev_include;
        res
    }

    fn flush_pending_limbo(&mut self) -> Result<(), String> {
        while !self.pending_limbo_after_dying.is_empty() {
            let batch = std::mem::take(&mut self.pending_limbo_after_dying);
            for (limbo_tid, limbo_killer) in batch {
                self.dispatch_limbo_wait_heal(&limbo_tid, &limbo_killer)?;
            }
        }
        Ok(())
    }

    fn drain_dying_entities(&mut self, finalized_dead: &mut Vec<String>) -> Result<(), String> {
        while !self.pending_dying_entities.is_empty() {
            let batch = std::mem::take(&mut self.pending_dying_entities);
            let mut die_events: Vec<(String, String)> = Vec::new();
            for (dead_tid, killer_id) in batch {
                let is_dead = self
                    .get_entity(&dead_tid)
                    .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp);
                if !is_dead {
                    continue;
                }
                if self.defer_insert_death_if_needed(&dead_tid, &killer_id) {
                    continue;
                }
                let mut obd_ctx = ExecutionContext::new(&dead_tid, "");
                obd_ctx.param_entity_id = Some(killer_id.clone());
                self.dispatch_event("OnBeforeDying", Some(&dead_tid), &mut obd_ctx)?;
                self.dispatch_event("OnBeingLimbo", Some(&dead_tid), &mut obd_ctx)?;
                let is_limbo = self
                    .get_entity(&dead_tid)
                    .is_some_and(|e| e.in_deathrattle_limbo);
                if is_limbo {
                    self.strip_for_deathrattle_with_lifecycle(&dead_tid)?;
                    self.active_deathrattle_entities.insert(dead_tid.clone());
                    let dr_res = self.dispatch_event("OnDeathrattle", Some(&dead_tid), &mut obd_ctx);
                    self.active_deathrattle_entities.remove(&dead_tid);
                    dr_res?;
                    if !killer_id.is_empty() {
                        let mut tdr_ctx = ExecutionContext::new(&killer_id, "");
                        tdr_ctx.param_entity_id = Some(dead_tid.clone());
                        self.dispatch_event("OnTriggerDeathrattle", Some(&killer_id), &mut tdr_ctx)?;
                    }
                    let held_by_elation = self.in_elation_time
                        && self
                            .get_entity(&dead_tid)
                            .is_some_and(|e| e.elation_insert_limbo);
                    let has_pending_insert = self.pending_deathrattle_together > 0
                        || held_by_elation
                        || self
                            .get_entity(&dead_tid)
                            .is_some_and(|e| e.pending_deathrattle_actions > 0)
                        || self
                            .pending_inserts
                            .iter()
                            .any(|ins| ins.actor_id == dead_tid);
                    if !has_pending_insert {
                        if let Some(e) = self.get_entity_mut(&dead_tid) {
                            e.in_deathrattle_limbo = false;
                            e.elation_insert_limbo = false;
                            e.die_immediately_after_deathrattle = false;
                        }
                    }
                }
                let dead_info = self
                    .get_entity(&dead_tid)
                    .filter(|e| e.current_hp <= 0.0 && !e.is_infinite_hp)
                    .map(|e| (e.is_enemy, e.is_memosprite, e.in_deathrattle_limbo));
                if let Some((is_enemy, is_memosprite, still_limbo)) = dead_info {
                    self.ready_queue.retain(|n| n != &dead_tid);
                    self.natural_due_names.remove(&dead_tid);
                    if is_enemy || is_memosprite {
                        if still_limbo {
                            if let Some(e) = self.get_entity_mut(&dead_tid) {
                                e.deferred_listen_die = true;
                                e.deferred_listen_die_killer = killer_id;
                            }
                        } else {
                            die_events.push((dead_tid.clone(), killer_id));
                        }
                    }
                    if !finalized_dead.contains(&dead_tid) {
                        finalized_dead.push(dead_tid);
                    }
                }
            }
            for (dead_tid, killer_id) in die_events {
                self.dispatch_listen_die_once(&dead_tid, &killer_id)?;
            }
        }
        Ok(())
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

    pub fn dispatch_event_ex(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        exclude_uid: Option<u64>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views();
        let entity_positions: FxHashMap<String, usize> = self
            .entities
            .iter()
            .enumerate()
            .map(|(i, e)| (e.name.clone(), i))
            .collect();
        let propagate_newly_added = matches!(
            event_name,
            "OnBeforeHitAll" | "OnBeforeBeingHitAll" | "OnBeforeHit" | "OnBeforeBeingHit"
        );
        let is_mod_lifecycle_listen = matches!(
            event_name,
            "OnListenModifierAdd"
                | "OnListenModifierOnStack"
                | "OnListenModifierRemove"
                | "OnModifierAdd"
                | "OnModifierOnStack"
                | "OnModifierRemove"
                | "OnAddModifierSuc"
        );
        let mut initial_next_uid = self.modifier_engine.next_uid_snapshot();
        let mut dispatched_cbs: FxHashSet<(u64, usize)> = FxHashSet::default();
        let max_passes = if propagate_newly_added { 5 } else { 1 };

        for pass in 0..max_passes {
            if pass > 0 {
                let cur_next_uid = self.modifier_engine.next_uid_snapshot();
                if cur_next_uid == initial_next_uid {
                    break;
                }
                initial_next_uid = cur_next_uid;
            }
            let cbs = self.modifier_engine.collect_event_callbacks(
                &self.bundle,
                event_name,
                owner_id,
                None,
                ctx.param_entity_id.as_deref(),
                exclude_uid,
                None,
                Some(&entity_positions),
                Some(&self.entities),
            );
            let batch: Vec<_> = if pass == 0 {
                cbs
            } else {
                cbs.into_iter()
                    .filter(|c| !dispatched_cbs.contains(&(c.mod_uid, c.cb_idx)))
                    .collect()
            };
            if batch.is_empty() {
                break;
            }
            for cb_ref in batch {
                dispatched_cbs.insert((cb_ref.mod_uid, cb_ref.cb_idx));
                let guard_key = (cb_ref.mod_uid, event_name.to_string());
                if is_mod_lifecycle_listen && self.active_listener_events.contains(&guard_key) {
                    continue;
                }
                // Re-check liveness before executing each callback
                let Some((m_caster, m_ref)) = self
                    .modifier_engine
                    .get_modifier(cb_ref.mod_uid)
                    .map(|m| (m.caster_id.clone(), m.reference_mod_name.clone()))
                else {
                    continue;
                };
                let tasks = {
                    let Some(def) = self
                        .bundle
                        .lookup_modifier_with_ref(&cb_ref.mod_name, &m_ref, &cb_ref.ability_name)
                    else {
                        continue;
                    };
                    let Some(list) = def.callbacks_by_event.get(event_name) else {
                        continue;
                    };
                    let Some(cb) = list.iter().find(|c| c.cb_idx == cb_ref.cb_idx) else {
                        continue;
                    };
                    cb.tasks.clone()
                };
                let mut sub_ctx = ctx.clone();
                sub_ctx.caster_id = m_caster;
                sub_ctx.modifier_owner_id = Some(cb_ref.owner_id.clone());
                sub_ctx.modifier_uid = Some(cb_ref.mod_uid);
                sub_ctx.ability_name = cb_ref.ability_name.clone();
                if is_mod_lifecycle_listen {
                    self.active_listener_events.insert(guard_key.clone());
                }
                let is_on_phase1 = event_name == "OnPhase1";
                let phase1_top_level = is_on_phase1 && self.attack_scope_depth == 0;
                if is_on_phase1 {
                    self.in_modifier_phase1_depth += 1;
                    self.attack_scope_depth += 1;
                }
                let mut exec_res = self.execute_tasks(&tasks, &mut sub_ctx);
                if is_on_phase1 {
                    self.attack_scope_depth = self.attack_scope_depth.saturating_sub(1);
                    if phase1_top_level && exec_res.is_ok() && !self.merged_attack_scope_active {
                        exec_res = self.settle_attack_boundary();
                    }
                    self.in_modifier_phase1_depth = self.in_modifier_phase1_depth.saturating_sub(1);
                }
                if is_mod_lifecycle_listen {
                    self.active_listener_events.remove(&guard_key);
                }
                exec_res?;

                // Propagate mutable DamageData / HealData mutations back to caller context
                if sub_ctx.damage_data.is_some() {
                    ctx.damage_data = sub_ctx.damage_data;
                }
                if sub_ctx.heal_data.is_some() {
                    ctx.heal_data = sub_ctx.heal_data;
                }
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
        let check_layer_hint = self.v2_modifier_oracle_enabled && tasks.len() >= 2;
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

    pub fn execute_task(&mut self, task: &Value, ctx: &mut ExecutionContext) -> Result<(), String> {
        let Some(map) = task.as_object() else {
            return Ok(());
        };
        let t = map.get("$type").and_then(Value::as_str).unwrap_or("");
        if t.is_empty() {
            return Ok(());
        }
        self.task_count += 1;

        match t {
            // ==================== Control Flow ====================
            "RPG.GameCore.SequenceConfig" | "RPG.GameCore.ApplyOperation" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
            }
            "RPG.GameCore.PerformDelayExecute" => {
                let tlist = map
                    .get("PerformTaskList")
                    .or_else(|| map.get("TaskList"))
                    .and_then(Value::as_array)
                    .cloned();
                if let Some(list) = tlist {
                    if map.contains_key("TargetType") {
                        self.sync_views();
                        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                        for tid in targets {
                            let mut sub = ctx.clone_with_param(Some(tid.clone()));
                            sub.ability_target_ids = vec![tid];
                            self.execute_tasks(&list, &mut sub)?;
                        }
                    } else {
                        self.execute_tasks(&list, ctx)?;
                    }
                }
            }
            "RPG.GameCore.RandomConfig" => {
                if let Some(Value::Array(tlist)) = map.get("TaskList") {
                    if !tlist.is_empty() {
                        let mut best_idx = 0usize;
                        let mut picked_branch: Option<usize> = None;
                        if self.aha_active
                            && ctx.caster_id == self.aha_be_name
                            && ctx.ability_name.starts_with("BattleEventAbility_Elation_00_Skill41")
                            && self.aha_bounce_cursor < self.aha_bounces.len()
                        {
                            let item = self.aha_bounces[self.aha_bounce_cursor].clone();
                            let br = if item.0 == "light" { 0usize } else { 1usize };
                            if br < tlist.len() {
                                self.aha_bounce_cursor += 1;
                                *self.aha_current_bounce.lock().unwrap() = Some(item);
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
                        match &tlist[best_idx] {
                            Value::Object(_) => self.execute_task(&tlist[best_idx], ctx)?,
                            Value::Array(arr) => self.execute_tasks(arr, ctx)?,
                            _ => {}
                        }
                    }
                }
            }
            "RPG.GameCore.PredicateTaskList" => {
                self.sync_views();
                let is_random_chance = map
                    .get("Predicate")
                    .and_then(|p| p.get("$type"))
                    .and_then(Value::as_str)
                    == Some("RPG.GameCore.ByRandomChance");
                let mut action_delay_override: Option<bool> = None;
                if is_random_chance && !self.enemy_action_delay_deltas.is_empty() {
                    if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) =
                        (map.get("SuccessTaskList"), map.get("FailedTaskList"))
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
                                            for (d_av, d_uid, d_val, used) in self.enemy_action_delay_deltas.iter_mut() {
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
                } else if self.v2_modifier_oracle_enabled && is_random_chance {
                    let mut hint_mods = Vec::new();
                    if let Some(sl) = map.get("SuccessTaskList") {
                        Self::collect_task_modifier_names(sl, &mut hint_mods);
                    }
                    let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
                    let r = eval_predicate(self, map.get("Predicate"), ctx);
                    self.pending_chance_hint_mods = prev;
                    r?
                } else {
                    eval_predicate(self, map.get("Predicate"), ctx)?
                };
                let (taken_key, skipped_key) = if passed {
                    ("SuccessTaskList", "FailedTaskList")
                } else {
                    ("FailedTaskList", "SuccessTaskList")
                };
                if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                    (map.get(taken_key), map.get(skipped_key))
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
                if let Some(Value::Array(list)) = map.get(taken_key) {
                    self.execute_tasks(list, ctx)?;
                }
            }
            "RPG.GameCore.SwitchCase" => {
                self.sync_views();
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
            "RPG.GameCore.SwitchCaseByDynamicValue" => {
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
            "RPG.GameCore.SwitchCaseByTeammateCount" => {
                self.sync_views();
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
            "RPG.GameCore.SwitchCaseByAttackDamageType" => {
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
            "RPG.GameCore.LoopExecuteTaskList"
            | "RPG.GameCore.LoopExecuteTaskListWithInterval" => {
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
            "RPG.GameCore.ConditionLoopExecuteTaskList"
            | "RPG.GameCore.ConditionLoopExecuteTaskListWithInterval" => {
                let max_iter = self
                    .eval_dynamic_value(map.get("MaxLoopCount"), ctx, 64.0)
                    .round_ties_even()
                    .clamp(1.0, 256.0) as usize;
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for _ in 0..max_iter {
                        self.sync_views();
                        if !eval_predicate(self, map.get("Predicate"), ctx)? {
                            break;
                        }
                        self.execute_tasks(tl, ctx)?;
                    }
                }
            }
            "RPG.GameCore.Retarget" | "GLOABNLLLEL" => {
                let mut use_ctx_opt: Option<ExecutionContext> = None;
                let mut matched = self.resolve_retarget_matches(map, ctx)?;
                if matched.is_empty()
                    && map.get("IncludeLimbo").and_then(Value::as_bool).unwrap_or(false)
                    && !self.include_limbo
                {
                    let prev_limbo = self.include_limbo;
                    let prev_phase_limbo = self.include_phase_limbo;
                    self.include_limbo = true;
                    self.include_phase_limbo = true;
                    let mut retry_ctx = ctx.clone();
                    if let Some(spec) = retry_ctx.template_param_target_spec.clone() {
                        if retry_ctx.template_param_targets.is_empty() {
                            self.sync_views();
                            let refetched = resolve_target_type(self, Some(&spec), &retry_ctx);
                            if !refetched.is_empty() {
                                retry_ctx.template_param_targets = refetched;
                            }
                        }
                    }
                    let retry_res = self.resolve_retarget_matches(map, &retry_ctx);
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
                        let mut sub = use_ctx_opt
                            .as_ref()
                            .unwrap_or(ctx)
                            .clone_with_param(Some(tid.clone()));
                        sub.ability_target_ids = vec![tid];
                        sub.set_delay_zero_batch = std::mem::take(&mut shared_set_delay_batch);
                        sub.set_delay_zero_prev_av = std::mem::take(&mut shared_set_delay_prev_av);
                        let res = self.execute_tasks(tl, &mut sub);
                        shared_set_delay_batch = std::mem::take(&mut sub.set_delay_zero_batch);
                        shared_set_delay_prev_av = std::mem::take(&mut sub.set_delay_zero_prev_av);
                        if let Err(e) = res {
                            loop_res = Err(e);
                            break;
                        }
                        if sub.damage_data.is_some() {
                            ctx.damage_data = sub.damage_data;
                        }
                        if sub.heal_data.is_some() {
                            ctx.heal_data = sub.heal_data;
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
            "RPG.GameCore.RetargetList" => {
                self.sync_views();
                let prev_limbo = self.include_limbo;
                if map.get("IncludeLimbo").and_then(Value::as_bool).unwrap_or(false) {
                    self.include_limbo = true;
                }
                let candidates = resolve_target_type(self, map.get("TargetType"), ctx);
                self.include_limbo = prev_limbo;
                let pred = map.get("Predicate");
                let mut matched = Vec::with_capacity(candidates.len());
                for cid in candidates {
                    let sub = ctx.clone_with_param(Some(cid.clone()));
                    if eval_predicate(self, pred, &sub)? {
                        matched.push(cid);
                    }
                }
                if matched.is_empty() {
                    if let Some(Value::Array(fail_tl)) = map.get("FailedTaskList") {
                        self.execute_tasks(fail_tl, ctx)?;
                    }
                } else if let Some(Value::Array(tl)) = map.get("TaskList") {
                    let first = matched[0].clone();
                    let mut sub = ctx.clone_with_param(Some(first));
                    sub.template_param_targets = matched;
                    self.execute_tasks(tl, &mut sub)?;
                    if sub.damage_data.is_some() {
                        ctx.damage_data = sub.damage_data;
                    }
                    if sub.heal_data.is_some() {
                        ctx.heal_data = sub.heal_data;
                    }
                }
            }
            "RPG.GameCore.LoopTargetList" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else if !ctx.template_param_targets.is_empty() {
                    ctx.template_param_targets.clone()
                } else {
                    ctx.ability_target_ids.clone()
                };
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for tid in targets {
                        let mut sub = ctx.clone_with_param(Some(tid.clone()));
                        sub.ability_target_ids = vec![tid];
                        self.execute_tasks(tl, &mut sub)?;
                        if sub.damage_data.is_some() {
                            ctx.damage_data = sub.damage_data;
                        }
                        if sub.heal_data.is_some() {
                            ctx.heal_data = sub.heal_data;
                        }
                    }
                }
            }
            "RPG.GameCore.Remodifier" => {
                self.sync_views();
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
            "RPG.GameCore.FireProjectile"
            | "RPG.GameCore.NewFireProjectile"
            | "RPG.GameCore.FireMultiProjectile"
            | "RPG.GameCore.FireMultiProjectiles"
            | "RPG.GameCore.FireWaveProjectile" => {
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
            "RPG.GameCore.TriggerParallelAbility" => {
                self.exec_trigger_parallel_ability(map, ctx)?;
            }
            "RPG.GameCore.TriggerAbility" => {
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
                    self.sync_views();
                    let targets = if entry.contains_key("TargetType") {
                        resolve_target_type(self, entry.get("TargetType"), ctx)
                    } else {
                        vec![ctx.caster_id.clone()]
                    };
                    let inherent = if entry.contains_key("AbilityInherentTargetType") {
                        resolve_target_type(self, entry.get("AbilityInherentTargetType"), ctx)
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
            "RPG.GameCore.DefineDynamicValue"
            | "RPG.GameCore.SetDynamicValue"
            | "RPG.GameCore.SetDynamicValueInRange" => {
                self.sync_views();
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
            "RPG.GameCore.SetDynamicValueByAddValue" => {
                self.sync_views();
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
                    if let Some(td) = ctx.template_dynamics.as_mut() {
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
                            .or_else(|| self.entity_dynamics.get(&(tid.clone(), kh)).copied())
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
            "RPG.GameCore.SetDynamicValueByCountOfBaseType" => {
                self.sync_views();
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
            "RPG.GameCore.SetDynamicValueByProperty" | "RPG.GameCore.SetDynamicValueByHPRatio" => {
                self.sync_views();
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
            "RPG.GameCore.SetDynamicValueByModifierValue" => {
                self.sync_views();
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
                    .or_else(|| self.read_modifier_value(&read_tid, &mname, vtype, ctx.modifier_uid))
                    .unwrap_or(0.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "RPG.GameCore.SetDynamicValueByBPChange" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let raw = ctx.change_value;
                let val = if map.get("ValueType").and_then(Value::as_str) == Some("AbsDelta") {
                    raw.abs()
                } else {
                    raw
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "RPG.GameCore.SetDynamicValueByCurrentBP" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = self.sp.current_sp as f64;
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "RPG.GameCore.SetDynamicValueByMaxBP" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = self.sp.max_sp as f64;
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "RPG.GameCore.SetDynamicValueBySkillProperty" => {
                // 对齐 `dynamic_ops.py::_op_set_dynamic_value_by_skill_property`：
                // 从读目标单位指定 SkillTriggerKey 的技能行读取属性（常见为 BPNeed/SPNeed），
                // 再叠加 `skill_property_overrides` 的 Set/Mul/Add。
                self.sync_views();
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
                // NOTE: Python 另有 `rt.get_skill_sp_need_override` 覆盖 SPNeed；
                // Rust 侧暂无该通道，遇到需要它的用例再补。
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
            "RPG.GameCore.AddModifier" => {
                self.sync_views();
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
                    let mut add_ctx = ctx.clone();
                    if inherit == "TargetSelf" {
                        add_ctx.caster_id = tid.clone();
                    } else if inherit == "CasterSelf" {
                        if let Some(oid) = &ctx.modifier_owner_id {
                            add_ctx.caster_id = oid.clone();
                        }
                    }
                    let mut hit_ok = true;
                    let mut oracle_consumed = false;
                    if let Some(c) = chance_val {
                        if c <= 0.0 {
                            hit_ok = false;
                        } else {
                            let caster_is_enemy = self.get_entity(&add_ctx.caster_id).map(|e| e.is_enemy);
                            let tgt_is_enemy = self.get_entity(&tid).map(|e| e.is_enemy);
                            if let (Some(c_enemy), Some(t_enemy)) = (caster_is_enemy, tgt_is_enemy) {
                                if c_enemy && !t_enemy {
                                    if self.v2_modifier_oracle_enabled {
                                        hit_ok = self.check_v2_modifier_oracle(&add_ctx.caster_id, &tid, &mod_name);
                                        oracle_consumed = hit_ok;
                                    } else {
                                        let eff_res = self.calculate_entity_stat(&tid, StatType::EffectRes, false, None);
                                        let atk_ehr = self
                                            .get_entity(&add_ctx.caster_id)
                                            .map(|e| e.base_effect_hit_rate)
                                            .unwrap_or(0.0);
                                        if c * (1.0 + atk_ehr) * (1.0 - eff_res).max(0.0) < 0.5 {
                                            hit_ok = false;
                                        }
                                    }
                                } else if t_enemy {
                                    let atk_ehr = self.calculate_entity_stat(&add_ctx.caster_id, StatType::Ehr, false, None);
                                    let eff_res = self.calculate_entity_stat(&tid, StatType::EffectRes, false, None);
                                    let eff_prob = c * (1.0 + atk_ehr) * (1.0 - eff_res).max(0.0);
                                    if eff_prob <= 1e-9 {
                                        hit_ok = false;
                                    } else if eff_prob < 1.0 - 1e-9 {
                                        if self.v2_modifier_oracle_enabled {
                                            hit_ok = self.check_v2_modifier_oracle(&add_ctx.caster_id, &tid, &mod_name);
                                            oracle_consumed = hit_ok;
                                        } else if has_success_tasks || has_fail_tasks {
                                            hit_ok = eff_prob >= 0.5;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let succeeded = if hit_ok {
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
                            &add_ctx,
                        )?
                        .is_some()
                    } else {
                        false
                    };
                    if succeeded {
                        if self.v2_modifier_oracle_enabled && !oracle_consumed {
                            if !self.v2_modifier_timeline.lock().unwrap().is_empty() {
                                self.consume_v2_mod_applied(&add_ctx.caster_id, &tid, &mod_name);
                            } else {
                                let _ = self.check_v2_modifier_oracle(&add_ctx.caster_id, &tid, &mod_name);
                            }
                        }
                        if let Some(Value::Array(st)) = map.get("SuccessTaskList") {
                            let mut s_ctx = ctx.clone();
                            s_ctx.param_entity_id = Some(tid.clone());
                            self.execute_tasks(st, &mut s_ctx)?;
                        }
                    } else if let Some(Value::Array(ft)) = map.get("FailTaskList") {
                        let mut f_ctx = ctx.clone();
                        f_ctx.param_entity_id = Some(tid.clone());
                        self.execute_tasks(ft, &mut f_ctx)?;
                    }
                }
            }
            "RPG.GameCore.DefineHPSharedGroup" => {
                self.sync_views();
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
            "RPG.GameCore.ClearHPSharedGroup" => {
                self.sync_views();
                let mains = resolve_target_type(self, map.get("MainTarget"), ctx);
                if !mains.is_empty() {
                    self.hp_shared_groups
                        .retain(|sid, mid| !mains.contains(mid) && !mains.contains(sid));
                }
            }
            "RPG.GameCore.RemoveModifier" => {
                self.sync_views();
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
                        .get_owner_modifier_uids(&tid, Some(&mod_name))
                        .into_iter()
                        .filter(|&uid| {
                            !only_caster
                                || self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| m.caster_id == ctx.caster_id)
                        })
                        .collect();
                    for uid in uids {
                        self.destroy_modifier_with_lifecycle(uid)?;
                    }
                }
            }
            "RPG.GameCore.RemoveSelfModifier" => {
                if let Some(uid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        for (&k, &v) in &m.dynamic_values {
                            ctx.local_dynamics.entry(k).or_insert(v);
                        }
                    }
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
            "RPG.GameCore.InfectModifier" => {
                self.sync_views();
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
            "RPG.GameCore.StackProperty" | "RPG.GameCore.ModifyProperty" => {
                let prop_name = map.get("Property").and_then(Value::as_str).unwrap_or("");
                let val = self.eval_dynamic_value(
                    map.get("ModifyValue")
                        .or_else(|| map.get("PropertyValue"))
                        .or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                if t == "RPG.GameCore.ModifyProperty" && prop_name == "CurExtraSpecialSP" {
                    self.sync_views();
                    let targets = if map.contains_key("TargetType") {
                        resolve_target_type(self, map.get("TargetType"), ctx)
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
            "RPG.GameCore.SetModifierDynamicValue" => {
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
                    self.sync_views();
                    let targets = if map.contains_key("TargetType") {
                        resolve_target_type(self, map.get("TargetType"), ctx)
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
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.dynamic_values.insert(kh, new_val);
                    }
                    if (new_val - old_val).abs() > 1e-12 {
                        self.check_dynamic_value_changes(None, Some(uid), kh, old_val, new_val)?;
                    }
                }
            }
            "RPG.GameCore.HitDamageSplit" => {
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
            "RPG.GameCore.ModifyDamageData" => {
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
            "RPG.GameCore.ModifyHealData" => {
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
            "RPG.GameCore.ModifyActionDelay" => {
                self.sync_views();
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
            "RPG.GameCore.ModifyCurrentSkillDelayCost" => {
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
                if self.diag_trace_enabled {
                    self.delay_diag.push((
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
            "RPG.GameCore.ResetActionDelay" => {
                self.sync_views();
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
            "RPG.GameCore.SetActionDelayNearTarget" => {
                self.sync_views();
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
            "RPG.GameCore.SetControlSkillMapping" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
            "RPG.GameCore.ModifySP" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                    let uses_special = self
                        .get_entity(&ep_tid)
                        .is_some_and(|e| e.uses_special_sp);
                    if !ignore_block && uses_special && !(mfunc == "Set" && ep_tid == ctx.caster_id) {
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
            "RPG.GameCore.ModifySPNew" | "RPG.GameCore.ModifySpecialSP" => {
                self.sync_views();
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
                    let uses_special = self
                        .get_entity(&ep_tid)
                        .is_some_and(|e| e.uses_special_sp);
                    if !ignore_block && uses_special {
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
            "RPG.GameCore.ModifyTeamBoostPoint" | "RPG.GameCore.ModifyBP" => {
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
                if delta > 0 {
                    self.sp.generate(delta, &ctx.caster_id, &ctx.ability_name, self.current_av);
                } else if delta < 0 {
                    self.consume_sp_with_boost(&ctx.caster_id, -delta, &ctx.ability_name);
                }
                if delta != 0 {
                    let mut sp_ctx = ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                    sp_ctx.change_value = delta as f64;
                    self.dispatch_event("OnSPChange", Some(&ctx.caster_id), &mut sp_ctx)?;
                    self.dispatch_listen_bp_change(&ctx.caster_id, delta)?;
                }
            }
            "RPG.GameCore.ModifyTeamBoostPointMax" => {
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
            "RPG.GameCore.ModifyElationPoint" => {
                let delta = self.eval_dynamic_value(
                    map.get("AddValue").or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                self.modify_elation_points(delta, false)?;
            }

            // ==================== Combat Ops ====================
            "RPG.GameCore.DamageByAttackProperty" => {
                self.exec_damage_by_attack_property(map, ctx)?;
            }
            "RPG.GameCore.DamagePerformFinish" => {
                self.settle_attack_boundary()?;
            }
            "RPG.GameCore.SummonMonster" => {
                self.exec_summon_monster(map, ctx)?;
            }
            "RPG.GameCore.InfiniteWaveAddCurWaveMaxCount" => {
                let delta = self.eval_dynamic_value(map.get("AddDelta"), ctx, 0.0).round() as i64;
                self.infinite_wave_max_count = (self.infinite_wave_max_count as i64 + delta).max(0) as usize;
            }
            "RPG.GameCore.LevelChallengeTurnAcc" => {
                self.challenge_turns_elapsed += 1;
            }
            "RPG.GameCore.RecordEntityFormationIndex" => {
                self.sync_views();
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
            "RPG.GameCore.ClearRecordEntityFormation" => {
                self.recorded_formation_slots.clear();
                for e in &self.entities {
                    if e.is_enemy && !e.is_stage_controller && !e.is_battle_event && !e.is_countdown && e.current_hp <= 0.0 && !e.in_deathrattle_limbo {
                        self.removed_from_formation.insert(e.name.clone());
                    }
                }
            }
            "RPG.GameCore.InfiniteWaveNextMonsterId" => {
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
            "RPG.GameCore.CreateBattleEvent" => {
                self.exec_create_battle_event(map, ctx)?;
            }
            "RPG.GameCore.CreateServant" => {
                self.exec_create_servant(map, ctx)?;
            }
            "RPG.GameCore.SetCurrentTurnActionEntity" => {
                self.sync_views();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if let Some(first) = targets.into_iter().next() {
                    self.override_turn_action_entity_id = Some(first);
                }
            }
            "RPG.GameCore.AttachAvatarChange" => {
                self.exec_attach_avatar_change(map, ctx)?;
            }
            "RPG.GameCore.DetachAvatarChange" => {
                self.exec_detach_avatar_change(map, ctx)?;
            }
            "RPG.GameCore.HealHP" => {
                self.exec_heal_hp(map, ctx)?;
            }
            "RPG.GameCore.SetHP" => {
                self.sync_views();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let change_reason = str_val(map.get("ChangeReason"));
                if map.contains_key("ModifyRatio") {
                    let ratio = self.eval_dynamic_value(map.get("ModifyRatio"), ctx, -1.0);
                    if ratio >= 0.0 {
                        for tid in targets {
                            let eligible = self.get_entity(&tid).is_some_and(|e| {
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
            "RPG.GameCore.LoseHP" | "RPG.GameCore.LoseHPByRatio" => {
                self.sync_views();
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
                        if self.diag_trace_enabled && is_enemy && actual_loss > 1000.0 {
                            self.delay_diag.push((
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
            "RPG.GameCore.IncludeTaskListTemplate"
            | "RPG.GameCore.IncludeGlobalTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
            }
            "RPG.GameCore.TriggerParallelTaskListTemplate" => {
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
            "RPG.GameCore.TaskTemplateFetchParamSequence" => {
                let pname = map.get("ParamName").and_then(Value::as_str).unwrap_or("");
                if !pname.is_empty() {
                    if let Some(seq) = ctx.template_param_sequences.get(pname).cloned() {
                        self.execute_tasks(&seq, ctx)?;
                    }
                }
            }
            "RPG.GameCore.ShowBattleCardBuffSelection" => {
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
            "RPG.GameCore.AutoUseUltraSkill" => {
                self.exec_auto_use_ultra_skill(map, ctx);
            }

            // ==================== Extended Dynamic Value Ops ====================
            "RPG.GameCore.SetDynamicValueByVariateType" => {
                self.sync_views();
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
            "RPG.GameCore.SetDynamicValueByDamageDataProperty" => {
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
            "RPG.GameCore.SetDynamicValueByHealDataProperty" => {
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
            "RPG.GameCore.SetDynamicValueByCharacterCount" => {
                self.sync_views();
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
                        let mut sub = ctx.clone_with_param(Some(tid.clone()));
                        sub.caster_id = tid.clone();
                        if eval_predicate(self, Some(pred), &sub)? {
                            kept.push(tid);
                        }
                    }
                    targets = kept;
                }
                self.write_dynamic_scoped(map, ctx, kh, targets.len() as f64)?;
            }
            "RPG.GameCore.SetDynamicValueByCopying" => {
                self.sync_views();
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
                    if let Some(td) = ctx.template_dynamics.as_mut() {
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
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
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
            "RPG.GameCore.SetDynamicValueByAttackTargetCount" => {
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
            "RPG.GameCore.SetDynamicValueByChangeValue" => {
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
            "RPG.GameCore.DispelStatus" => {
                self.sync_views();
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
            "RPG.GameCore.LockTargetHP" => {
                self.sync_views();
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
            "RPG.GameCore.LockHP" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
            "RPG.GameCore.UnlockTargetHP" => {
                self.sync_views();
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
            "RPG.GameCore.EnableNegativeHP" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                            m.enabled_negative_hp = true;
                            m.enabled_negative_hp_targets.insert(tid);
                        }
                    }
                }
            }
            "FBCGHKLKHJN" | "RPG.GameCore.FBCGHKLKHJN" => {
                if map.get("MEPFOEEGBEA").and_then(Value::as_str) == Some("Disable") {
                    self.sync_views();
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
            "RPG.GameCore.ReinitProperty" => {
                self.sync_views();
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
                for tid in targets {
                    if prop == "BaseHP" && val > 0.0 {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.base_max_hp = val;
                            e.base_white_hp = val;
                            if e.current_hp > val {
                                e.current_hp = val;
                            }
                        }
                        self.sync_views();
                    } else if prop == "ElationEchoPoint" && map.contains_key("MaxValue") {
                        let max_v = self
                            .eval_dynamic_value(map.get("MaxValue"), ctx, 0.0)
                            .max(0.0);
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.elation_echo_point_max = Some(max_v);
                        }
                    }
                }
            }
            "RPG.GameCore.SetDieImmediately" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
            "RPG.GameCore.ForceKill" => {
                self.sync_views();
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
                            let griffin_mod = "MMonster_W4_Griffin_00_Debuff_Avatar_Status";
                            let mut has_griffin = self
                                .modifier_engine
                                .has_modifier(&tid, griffin_mod, None);
                            if !has_griffin {
                                if let Some(mname) = master_name.as_deref() {
                                    has_griffin = self
                                        .modifier_engine
                                        .has_modifier(mname, griffin_mod, None);
                                }
                            }
                            if has_griffin {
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
                    }
                }
            }
            "RPG.GameCore.UseSkillOneMore" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
            "RPG.GameCore.LockActionDelayChange" => {
                self.sync_views();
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
                            if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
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
            "RPG.GameCore.SetDynamicValueByStatusCount" => {
                self.sync_views();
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
            "RPG.GameCore.SetDynamicValueByBehaviorFlagCount" => {
                self.sync_views();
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
            "RPG.GameCore.AddRegardAsAttackType" => {
                self.sync_views();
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
            "RPG.GameCore.ClearRegardAsAttackType" => {
                self.sync_views();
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
            "RPG.GameCore.AddBehaviorFlagForModifier"
            | "RPG.GameCore.RemoveBehaviorFlagForModifier" => {
                self.sync_views();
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
                            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                                if caster_filter
                                    .as_ref()
                                    .is_some_and(|cf| !cf.contains(&m.caster_id))
                                {
                                    continue;
                                }
                                for fl in &flags {
                                    if is_add {
                                        m.behavior_flags.insert(fl.clone());
                                    } else {
                                        m.behavior_flags.remove(fl);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            b3 @ ("RPG.GameCore.SetResilience"
            | "BCOAEFIKBAO"
            | "PEMEHFIAHKI"
            | "RPG.GameCore.WaitParallelTimeStamp"
            | "RPG.GameCore.SetTargetUniqueName"
            | "RPG.GameCore.ReleaseTargetUniqueName"
            | "RPG.GameCore.OwnerEntityAddAbility"
            | "RPG.GameCore.AddStageAbilityByName"
            | "RPG.GameCore.StackWeakness"
            | "RPG.GameCore.ClearWeakness"
            | "RPG.GameCore.StackWeakResistance"
            | "RPG.GameCore.AddWeakByTeamAttackType"
            | "RPG.GameCore.StackStatusResistance"
            | "RPG.GameCore.RemoveShield"
            | "RPG.GameCore.StackShield"
            | "RPG.GameCore.InitShield"
            | "RPG.GameCore.ModifyShield"
            | "RPG.GameCore.ModifyShieldMax"
            | "RPG.GameCore.DamageStance") => {
                self.execute_batch3_task(b3, map, ctx)?;
            }

            b4 @ ("RPG.GameCore.SetDynamicValueByRandom"
            | "RPG.GameCore.SetEntityRelationGroup"
            | "RPG.GameCore.RemoveEntityFromRelationGroup"
            | "RPG.GameCore.TriggerModifierCustomEvent"
            | "RPG.GameCore.StackRedStance"
            | "LMJFLOFPDLL"
            | "RPG.GameCore.TriggerCustomString"
            | "RPG.GameCore.GlobalModifyInsertAbilityPriority"
            | "RPG.GameCore.ModifyEntityBoostPoint"
            | "RPG.GameCore.RemoveModifierByBehaviorFlag"
            | "RPG.GameCore.AttachSkillTypeDisable"
            | "DFDELJOIGBJ"
            | "NKLOMENKLHK"
            | "RPG.GameCore.RandomSelectInTargetList"
            | "RPG.GameCore.ModifySkillPropertyByName") => {
                self.execute_batch4_task(b4, map, ctx)?;
            }

            "RPG.GameCore.TurnInsertAbility" | "RPG.GameCore.TurnInsertAction" => {
                self.sync_views();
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
                let actors = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                    if self.diag_trace_enabled && (actors.is_empty() || ab_name.contains("Summon")) {
                        self.delay_diag.push((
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
                        self.pending_inserts.push(PendingInsertAbility {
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
                                    self.pending_inserts.push(PendingInsertAbility {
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
                            self.delay_diag.push((
                                self.current_av,
                                actor_id.clone(),
                                0.0,
                                0.0,
                                format!("insert_act({ins_name})"),
                                self.current_turn_entity.clone().unwrap_or_default(),
                                targets.clone(),
                            ));
                            self.pending_insert_actions.push(PendingInsertAction {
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
                        self.pending_insert_actions.push(PendingInsertAction {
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
                        });
                    }
                }
            }
            "RPG.GameCore.AbortInsertAbility" => {
                self.sync_views();
                let ab_name = str_val(map.get("AbilityName"));
                let tgt_spec = map.get("TargetFilter").or_else(|| map.get("TargetType"));
                let targets = tgt_spec.map(|spec| resolve_target_type(self, Some(spec), ctx));
                if !ab_name.is_empty() {
                    self.abort_pending_actions(targets.as_deref(), &ab_name)?;
                }
            }
            "RPG.GameCore.ExitBreakState" | "RPG.GameCore.ResetStance" => {
                self.sync_views();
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
            "RPG.GameCore.SetStanceCount" => {
                self.sync_views();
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
            "RPG.GameCore.TriggerStanceCountDown" => {
                // 1-to-1 with Python stage_ops.py::_op_trigger_stance_count_down + enemy_port.py::break_entity_toughness_and_deduct_hp
                self.sync_views();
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
                    if self.diag_trace_enabled {
                        self.delay_diag.push((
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
                        let owner_id_opt = self.modifier_engine.get_modifier_mut(muid).map(|m| {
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
                                if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                                    m.saved_toughness_dmg_reduction = Some(s);
                                }
                            }
                            if self.diag_trace_enabled {
                                self.delay_diag.push((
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
            "RPG.GameCore.SetMonsterPhase" => {
                self.sync_views();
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
                let mut targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                    // Pre-phase custom event (EnumIndex=4, Value=13)
                    let mut pre_ctx = ExecutionContext::new(tid.clone(), "");
                    pre_ctx.modifier_owner_id = Some(tid.clone());
                    let pre_ev = serde_json::json!({
                        "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "BattleAllEntity.GetAliveOrLimbo"
                        },
                        "IncludeLimbo": true,
                        "EventType": {"EnumIndex": 4, "Value": 13}
                    });
                    self.execute_tasks(&[pre_ev], &mut pre_ctx)?;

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
                    self.sync_views();
                    if was_broken_before && !now_broken {
                        if was_limbo_before {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.current_hp = old_hp;
                                e.vm_limbo_pending = true;
                            }
                            self.sync_views();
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
                            self.sync_views();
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
                        self.sync_views();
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
                        self.sync_views();
                    }
                    ph_res?;
                    let mut post_ctx = ExecutionContext::new(tid.clone(), "");
                    post_ctx.modifier_owner_id = Some(tid.clone());
                    post_ctx.param_entity_id = Some(tid.clone());
                    let post_ev = serde_json::json!({
                        "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                        "TargetType": {
                            "$type": "RPG.GameCore.TargetAlias",
                            "Alias": "Caster"
                        },
                        "IncludeLimbo": true,
                        "EventType": {"EnumIndex": 4, "Value": 8}
                    });
                    self.execute_tasks(&[post_ev], &mut post_ctx)?;
                    self.recompute_dirty_hp_ratio(&tid)?;
                }
            }
            "RPG.GameCore.SetEntityActionState" => {
                self.sync_views();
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
            "RPG.GameCore.AttachEntityDeparted" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                            m.attached_departed = true;
                            m.attached_departed_targets.insert(tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_departed = true;
                    }
                }
            }
            "RPG.GameCore.AttachEntityUnselectable" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                            m.attached_unselectable = true;
                            m.attached_unselectable_targets.insert(tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_unselectable = true;
                    }
                }
            }
            "RPG.GameCore.RemoveEntityFromTeamFormation"
            | "RPG.GameCore.AddEntityToTeamFormation" => {
                self.sync_views();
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
            "RPG.GameCore.SetCharacterFormation" => {
                let ftype = map.get("Type").and_then(Value::as_str).unwrap_or("");
                let is_active = map.get("IsActive").and_then(Value::as_bool);
                if !matches!(ftype, "Anchor" | "Follow" | "Fixed")
                    && is_active != Some(false)
                    && map.get("TeamFormationIndex").is_some_and(|v| !v.is_null())
                {
                    self.sync_views();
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
            "RPG.GameCore.StackCustomUnselectable" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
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
                            if let Some(uid) = ctx.modifier_uid {
                                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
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
            "RPG.GameCore.SetActionDelay" => {
                self.sync_views();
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
                            if self.diag_trace_enabled {
                                self.delay_diag.push((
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
            "DIHCJLDIMNA" | "RPG.GameCore.DIHCJLDIMNA" => {
                self.sync_views();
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
            "JDOLDFECMPL" | "RPG.GameCore.JDOLDFECMPL" => {
                let val = self.eval_dynamic_value(map.get("AJHHCOHFIFA"), ctx, 0.0);
                let mode = map.get("FKCKKFALPBK").and_then(Value::as_str).unwrap_or("");
                match mode {
                    "DADCFBHGLOH" => self.modify_elation_points(val, true)?,
                    "NOKLNMBGACJ" => self.modify_elation_points(-val, false)?,
                    _ => self.modify_elation_points(val, false)?,
                }
            }
            "IJJGPIPMNAE" | "RPG.GameCore.IJJGPIPMNAE" => {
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
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.dynamic_values.insert(kh, val);
                    }
                }
                if let Some(olp) = map.get("OLPAJJAEEHH") {
                    self.sync_views();
                    for tid in resolve_target_type(self, Some(olp), ctx) {
                        self.entity_dynamics.insert((tid, kh), val);
                    }
                }
            }
            "HGHNFLIFOGP" | "RPG.GameCore.HGHNFLIFOGP" | "LMKKFPJBAFD" | "RPG.GameCore.LMKKFPJBAFD" => {}
            "ELLFLJKDCAE" | "RPG.GameCore.ELLFLJKDCAE" => {
                self.sync_views();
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
                self.pending_elation_starts.push(PendingElationStart {
                    be_id: ctx.caster_id.clone(),
                    param_strings: p_strs,
                    units: candidates,
                });
            }
            "NMBCOGABNMC" | "RPG.GameCore.NMBCOGABNMC" => {
                self.sync_views();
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
                if let Some(td) = ctx.template_dynamics.as_mut() {
                    td.insert(kh, final_val);
                } else {
                    ctx.local_dynamics.insert(kh, final_val);
                }
            }
            "DKHNKLPFEJN" | "RPG.GameCore.DKHNKLPFEJN" => {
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
            "GDBOEBBNHLP" | "RPG.GameCore.GDBOEBBNHLP" => {
                let raw_amt = self.eval_dynamic_value(map.get("AHCBJENOJHJ"), ctx, 0.0);
                let amt = raw_amt.max(0.0);
                if amt > 0.0 {
                    self.sync_views();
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
                            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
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
                                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                                    m.properties.insert("ElationEchoPoint".to_string(), new_m);
                                }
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
            "GBNPHKMEIHA" | "RPG.GameCore.GBNPHKMEIHA" => {
                self.sync_views();
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let scope = map.get("AMEKHLANFKP").and_then(Value::as_str).unwrap_or("");
                let val = self.elation_points;
                if scope == "ContextAbility" || scope == "ContextTaskTemplate" {
                    if let Some(td) = ctx.template_dynamics.as_mut() {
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
            "RPG.GameCore.SetDynamicValueByElationTimeSkillCount" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let cnt = self.elation_time_units.len() as f64;
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "EGAIKBNEPOG" | "RPG.GameCore.EGAIKBNEPOG" => {
                self.sync_views();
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
                    }
                }
            }
            "DANFCLODJNK" | "RPG.GameCore.DANFCLODJNK" => {
                self.sync_views();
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
                    }
                }
            }

            "RPG.GameCore.SetModifierValue" => {
                self.sync_views();
                let targets = if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
                self.sync_views();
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
            "RPG.GameCore.SetDynamicString" => {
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
            "RPG.GameCore.TriggerSkipDeadHandler" => {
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
            "NIEELAKBEKI" | "RPG.GameCore.NIEELAKBEKI" => {
                self.sync_views();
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
            "RPG.GameCore.SetDynamicEntityParam" => {
                self.sync_views();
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
            "RPG.GameCore.DestroyBattleCharacter" => {
                self.sync_views();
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
                } else if map.contains_key("TargetType") {
                    resolve_target_type(self, map.get("TargetType"), ctx)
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
            "GBCBJOBGHNO" | "GIFBHKAGPEG" | "MHJOIIOMENF" => {}

            // Unhandled or visual/presentation no-op tasks: always record count, optionally error in strict mode
            other => {
                if !other.is_empty() {
                    *self
                        .unhandled_task_counts
                        .entry(other.to_string())
                        .or_insert(0) += 1;
                    if self.strict_unknown_tasks {
                        return Err(format!("Unimplemented Task type: {other}"));
                    }
                }
            }
        }

        Ok(())
    }

    fn dyn_scope_entities(
        &self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
    ) -> Vec<String> {
        let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
        if scope == "SummonerEntity" {
            let spec = map.get("TargetType");
            let default_spec = serde_json::json!({"Alias": "CasterSummoner"});
            let t = resolve_target_type(self, spec.or(Some(&default_spec)), ctx);
            return if let Some(first) = t.into_iter().next() {
                vec![first]
            } else {
                vec![ctx.caster_id.clone()]
            };
        }
        if scope == "TargetEntity" {
            if map.contains_key("TargetType") {
                return resolve_target_type(self, map.get("TargetType"), ctx);
            }
            let tid = ctx
                .modifier_owner_id
                .clone()
                .unwrap_or_else(|| ctx.caster_id.clone());
            return vec![tid];
        }
        if map.contains_key("TargetType") {
            let t = resolve_target_type(self, map.get("TargetType"), ctx);
            if !t.is_empty() {
                return t;
            }
        }
        if scope == "Modifier" {
            let tid = ctx
                .modifier_owner_id
                .clone()
                .unwrap_or_else(|| ctx.caster_id.clone());
            return vec![tid];
        }
        vec![ctx.caster_id.clone()]
    }

    fn write_dynamic_to_target(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
        target_id: &str,
        kh: i32,
        val: f64,
    ) -> Result<(), String> {
        if target_id.is_empty() {
            return Ok(());
        }
        let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
        let mut mod_target: Option<u64> = None;
        if let Some(uid) = ctx.modifier_uid {
            if scope == "Modifier" || scope == "ContextModifier" {
                mod_target = Some(uid);
            } else if !matches!(scope, "ContextCaster" | "SummonerEntity" | "TargetEntity") {
                let belongs_to_mod = self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                    let owner_ok = !map.contains_key("TargetType") || target_id == m.owner_id;
                    if !owner_ok {
                        return false;
                    }
                    m.dynamic_values.contains_key(&kh)
                        || self
                            .bundle
                            .lookup_modifier_with_ref(&m.name, &m.reference_mod_name, &m.ability_name)
                            .is_some_and(|def| def.dynamic_float_keys.contains(&kh))
                });
                if belongs_to_mod {
                    mod_target = Some(uid);
                }
            }
        }
        if (scope == "ContextAbility" || (scope.is_empty() && ctx.local_dynamics.contains_key(&kh)))
            && mod_target.is_none()
        {
            ctx.local_dynamics.insert(kh, val);
        }
        if let Some(uid) = mod_target {
            let old_val = self
                .modifier_engine
                .get_modifier(uid)
                .and_then(|m| m.dynamic_values.get(&kh).copied())
                .unwrap_or(0.0);
            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                m.dynamic_values.insert(kh, val);
            }
            self.check_dynamic_value_changes(None, Some(uid), kh, old_val, val)
        } else {
            let eff_ab = if !ctx.ability_name.is_empty() {
                ctx.ability_name.clone()
            } else if let Some(uid) = ctx.modifier_uid {
                self.modifier_engine
                    .get_modifier(uid)
                    .map(|m| m.ability_name.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if scope == "ContextAbility" && !eff_ab.is_empty() {
                let eq_key = (target_id.to_string(), eff_ab, kh);
                let old_val = self
                    .equip_dynamics
                    .get(&eq_key)
                    .copied()
                    .or_else(|| self.entity_dynamics.get(&(target_id.to_string(), kh)).copied())
                    .unwrap_or(0.0);
                self.equip_dynamics.insert(eq_key, val);
                return self.check_dynamic_value_changes(Some(target_id), None, kh, old_val, val);
            }
            if !eff_ab.is_empty() {
                let eq_key = (target_id.to_string(), eff_ab, kh);
                if let Some(eq_val) = self.equip_dynamics.get_mut(&eq_key) {
                    if target_id == "__LEVEL__" {
                        let old_val = *eq_val;
                        *eq_val = val;
                        return self.check_dynamic_value_changes(Some(target_id), None, kh, old_val, val);
                    }
                    *eq_val = val;
                }
            }
            self.set_entity_dynamic_and_notify(target_id, kh, val)
        }
    }

    fn resolve_retarget_matches(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
    ) -> Result<Vec<String>, String> {
        self.sync_views();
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
            let sub = ctx.clone_with_param(Some(cid.clone()));
            if eval_predicate(self, pred, &sub)? {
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
                    && !self.enemy_target_plan.is_empty()
                {
                    if !self.current_enemy_skill_has_damage {
                        matched.clear();
                    } else {
                        let now_av = self.current_av;
                        let mut picked_order: Vec<String> = Vec::new();
                        for (p_av, p_enemy, subs) in &self.enemy_target_plan {
                            if (p_av - now_av).abs() < 1.0
                                && (p_enemy.is_empty() || p_enemy == &ctx.caster_id)
                            {
                                if let Some(tlist) = subs
                                    .get(self.current_enemy_sub_idx)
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
                } else if matched.len() > cap
                    && enemy_cands.len() > cap
                    && self.has_enemy_retarget_oracle()
                {
                    let mut picked = self.pick_enemy_retarget_oracle(pick_caster, &enemy_cands);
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
            && !self.enemy_death_order_oracle.is_empty()
            && map.get("TaskList").is_some_and(Self::json_uses_param_entity)
        {
            let cur_av = self.current_av;
            let mut rank: FxHashMap<&str, usize> = FxHashMap::default();
            for (idx, (d_av, ename)) in self.enemy_death_order_oracle.iter().enumerate() {
                if (d_av - cur_av).abs() <= 0.10
                    && matched.iter().any(|c| c == ename)
                    && !rank.contains_key(ename.as_str())
                {
                    rank.insert(ename.as_str(), idx);
                }
            }
            if rank.len() >= 2 {
                let fallback = self.enemy_death_order_oracle.len() + 1;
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

    fn write_dynamic_scoped(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
        kh: i32,
        val: f64,
    ) -> Result<(), String> {
        let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
        if scope == "ContextTaskTemplate"
            || (scope.is_empty()
                && ctx
                    .template_dynamics
                    .as_ref()
                    .is_some_and(|td| td.contains_key(&kh)))
        {
            if let Some(td) = ctx.template_dynamics.as_mut() {
                td.insert(kh, val);
            } else {
                ctx.local_dynamics.insert(kh, val);
            }
            return Ok(());
        }
        let targets = self.dyn_scope_entities(map, ctx);
        for tid in targets {
            self.write_dynamic_to_target(map, ctx, &tid, kh, val)?;
        }
        Ok(())
    }

    fn value_has_wait_timestamp(v: &Value) -> bool {
        match v {
            Value::Array(arr) => arr.iter().any(Self::value_has_wait_timestamp),
            Value::Object(m) => {
                if m.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.WaitParallelTimeStamp") {
                    return true;
                }
                for k in ["TaskList", "SuccessTaskList", "FailedTaskList", "FailTaskList"] {
                    if let Some(Value::Array(sub)) = m.get(k) {
                        if sub.iter().any(Self::value_has_wait_timestamp) {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn tasks_have_wait_timestamp(tasks: &[Value]) -> bool {
        tasks.iter().any(Self::value_has_wait_timestamp)
    }

    fn exec_trigger_parallel_ability(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
    ) -> Result<(), String> {
        let mut entries: Vec<&serde_json::Map<String, Value>> = Vec::new();
        if let Some(Value::Array(plist)) = map.get("ParallelAbilityList") {
            for item in plist {
                if let Some(im) = item.as_object() {
                    entries.push(im);
                }
            }
        }
        if entries.is_empty() && map.get("AbilityName").is_some() {
            entries.push(map);
        }
        let mut resolved_calls: Vec<(String, String, Vec<String>, f64)> = Vec::new();
        for entry in entries {
            let ab_name = str_val(entry.get("AbilityName"));
            if ab_name.is_empty() || ab_name.ends_with("_Camera") || ab_name.contains("_Camera_") {
                continue;
            }
            self.sync_views();
            let targets = resolve_target_type(self, entry.get("TargetType"), ctx);
            if targets.is_empty() {
                continue;
            }
            let inherent = if entry.get("AbilityInherentTargetType").is_some() {
                resolve_target_type(self, entry.get("AbilityInherentTargetType"), ctx)
            } else {
                Vec::new()
            };
            let delay = if entry.contains_key("Delay") {
                self.eval_dynamic_value(entry.get("Delay"), ctx, 0.0)
            } else {
                0.0
            };
            for tid in targets {
                let child_targets = if !inherent.is_empty() {
                    inherent.clone()
                } else {
                    vec![tid.clone()]
                };
                resolved_calls.push((ab_name.clone(), tid, child_targets, delay));
            }
        }
        if resolved_calls.is_empty() {
            return Ok(());
        }
        let mut need_timeline = resolved_calls.iter().any(|(_, _, _, d)| *d > 0.0);
        if !need_timeline {
            for (ab_name, _, _, _) in &resolved_calls {
                if let Some(ab) = self.bundle.abilities.get(ab_name) {
                    if Self::tasks_have_wait_timestamp(&ab.on_start) {
                        need_timeline = true;
                        break;
                    }
                }
            }
        }
        if !need_timeline {
            for (ab_name, tid, child_targets, _) in resolved_calls {
                let mut sub = ExecutionContext::new(tid, ab_name.clone());
                sub.ability_target_ids = child_targets;
                sub.skill_target_ids = ctx.skill_target_ids.clone();
                sub.attack_target_ids = ctx.attack_target_ids.clone();
                sub.current_skill_type = ctx.current_skill_type.clone();
                sub.current_attack_type = ctx.current_attack_type.clone();
                self.execute_ability(&ab_name, sub, "OnStart")?;
            }
            return Ok(());
        }

        struct ParallelBranch {
            order: usize,
            base_time: f64,
            cur_time: f64,
            wake_time: f64,
            ab_name: String,
            tid: String,
            on_add: Vec<Value>,
            on_start: Vec<Value>,
            branch_ctx: ExecutionContext,
            frames: Vec<(Vec<Value>, usize, ExecutionContext)>,
            started: bool,
        }

        let mut queue: Vec<ParallelBranch> = Vec::new();
        for (idx_call, (ab_name, tid, child_targets, delay)) in resolved_calls.into_iter().enumerate() {
            let Some(ab) = self.bundle.abilities.get(&ab_name) else {
                continue;
            };
            let eff_targets = if ab.target_info_type == "SkillTargetEntityList" && !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else {
                child_targets
            };
            let mut b_ctx = ExecutionContext::new(tid.clone(), ab_name.clone());
            for &(dh, dv) in &ab.default_dynamic_floats {
                b_ctx.local_dynamics.entry(dh).or_insert(dv);
            }
            b_ctx.ability_target_ids = eff_targets.clone();
            b_ctx.skill_target_ids = if !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else {
                eff_targets
            };
            b_ctx.current_skill_type = ctx.current_skill_type.clone();
            b_ctx.current_attack_type = ctx.current_attack_type.clone();
            queue.push(ParallelBranch {
                order: idx_call,
                base_time: delay,
                cur_time: delay,
                wake_time: delay,
                ab_name,
                tid,
                on_add: ab.on_add.clone(),
                on_start: ab.on_start.clone(),
                branch_ctx: b_ctx,
                frames: Vec::new(),
                started: false,
            });
        }

        while !queue.is_empty() {
            let mut best_idx = 0usize;
            for i in 1..queue.len() {
                let ord = queue[i]
                    .wake_time
                    .total_cmp(&queue[best_idx].wake_time)
                    .then_with(|| queue[i].order.cmp(&queue[best_idx].order));
                if ord.is_lt() {
                    best_idx = i;
                }
            }
            let mut br = queue.swap_remove(best_idx);
            br.cur_time = br.wake_time;
            if !br.started {
                br.started = true;
                if !br.on_add.is_empty() && self.added_abilities.insert((br.tid.clone(), br.ab_name.clone())) {
                    self.execute_tasks(&br.on_add, &mut br.branch_ctx)?;
                }
                if !br.on_start.is_empty() {
                    br.frames.push((br.on_start.clone(), 0, br.branch_ctx.clone()));
                }
            }
            let mut requeued = false;
            while let Some(frame) = br.frames.last_mut() {
                if frame.1 >= frame.0.len() {
                    br.frames.pop();
                    continue;
                }
                let t_item = frame.0[frame.1].clone();
                frame.1 += 1;
                let Some(tm) = t_item.as_object() else {
                    continue;
                };
                let tt = tm.get("$type").and_then(Value::as_str).unwrap_or("");
                if tt == "RPG.GameCore.WaitParallelTimeStamp" {
                    let target_t = br.base_time + self.eval_dynamic_value(tm.get("WaitTime"), &frame.2, 0.0);
                    if target_t > br.cur_time + 1e-9 {
                        br.cur_time = target_t;
                        br.wake_time = target_t;
                        requeued = true;
                        break;
                    }
                    continue;
                }
                if tt == "RPG.GameCore.PredicateTaskList" && Self::value_has_wait_timestamp(&t_item) {
                    self.sync_views();
                    let cond = eval_predicate(self, tm.get("Predicate"), &frame.2)?; 
                    let sub_list = if cond {
                        tm.get("SuccessTaskList")
                    } else {
                        tm.get("FailedTaskList").or_else(|| tm.get("FailTaskList"))
                    };
                    if let Some(Value::Array(arr)) = sub_list {
                        if !arr.is_empty() {
                            let f_ctx_clone = frame.2.clone();
                            br.frames.push((arr.clone(), 0, f_ctx_clone));
                        }
                    }
                    continue;
                }
                if tt == "RPG.GameCore.IncludeTaskListTemplate" {
                    let tpl_name = str_val(tm.get("Name").or_else(|| tm.get("TemplateName")));
                    if !tpl_name.is_empty() {
                        let mod_name_opt = frame
                            .2
                            .modifier_uid
                            .and_then(|u| self.modifier_engine.get_modifier(u))
                            .map(|m| m.name.clone());
                        if let Some(tpl_tasks) = self
                            .bundle
                            .find_template(&tpl_name, &frame.2.ability_name, mod_name_opt.as_deref())
                            .map(|s| s.to_vec())
                        {
                            if Self::tasks_have_wait_timestamp(&tpl_tasks) {
                                let f_ctx_clone = frame.2.clone();
                                let sub_ctx = self.build_template_sub_ctx(tm, &f_ctx_clone, &tpl_name);
                                br.frames.push((tpl_tasks, 0, sub_ctx));
                                continue;
                            }
                        }
                    }
                }
                self.execute_task(&t_item, &mut frame.2)?;
            }
            if requeued {
                queue.push(br);
            }
        }
        Ok(())
    }

    fn build_template_sub_ctx(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
        tpl_name: &str,
    ) -> ExecutionContext {
        let mut sub = ctx.clone();
        let mut td = ctx.template_dynamics.clone().unwrap_or_default();
        if tpl_name.contains("SuperBreak") {
            td.entry(-949434255).or_insert(-1.0);
        }
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let v = self.eval_dynamic_value(Some(dv), ctx, 0.0);
                let h = dotnet_hash(dk);
                sub.local_dynamics.insert(h, v);
                td.insert(h, v);
            }
        }
        sub.template_dynamics = Some(td);
        if let Some(Value::Object(smap)) = map.get("DynamicStrings") {
            for (sk, sv) in smap {
                sub.custom_strings
                    .insert(sk.clone(), resolve_custom_str(Some(sv), ctx));
            }
        }
        if let Some(Value::Object(seqs)) = map.get("TemplateParamSequences") {
            for (pk, pv) in seqs {
                if let Some(arr) = pv
                    .as_array()
                    .or_else(|| pv.get("TaskList").and_then(Value::as_array))
                {
                    sub.template_param_sequences
                        .insert(pk.clone(), arr.clone());
                }
            }
        }
        if let Some(pt) = map.get("ParamTarget") {
            self.sync_views();
            let resolved = resolve_target_type(self, Some(pt), ctx);
            if let Some(first) = resolved.first() {
                sub.param_entity_id = Some(first.clone());
            }
            sub.template_param_targets = resolved;
            sub.template_param_target_spec = Some(pt.clone());
        }
        sub
    }

    fn exec_include_template(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let tpl_name = str_val(map.get("Name").or_else(|| map.get("TemplateName")));
        if tpl_name.is_empty() {
            return Ok(());
        }
        let mod_name_opt = ctx
            .modifier_uid
            .and_then(|u| self.modifier_engine.get_modifier(u))
            .map(|m| m.name.clone());
        let Some(tasks) = self
            .bundle
            .find_template(&tpl_name, &ctx.ability_name, mod_name_opt.as_deref())
            .map(|s| s.to_vec())
        else {
            return Ok(());
        };
        let mut sub = self.build_template_sub_ctx(map, ctx, &tpl_name);
        self.execute_tasks(&tasks, &mut sub)?;
        if sub.damage_data.is_some() {
            ctx.damage_data = sub.damage_data;
        }
        if sub.heal_data.is_some() {
            ctx.heal_data = sub.heal_data;
        }
        Ok(())
    }

    fn resolve_targets_or_owner_fallback(
        &self,
        tgt_spec: Option<&Value>,
        ctx: &ExecutionContext,
    ) -> Vec<String> {
        if tgt_spec.is_some() {
            return resolve_target_type(self, tgt_spec, ctx);
        }
        let fallback = ctx
            .modifier_owner_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.caster_id);
        if fallback.is_empty() {
            Vec::new()
        } else {
            vec![fallback.to_string()]
        }
    }

    fn exec_add_common_skill_pool(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let pool_name = map.get("MBDAKKKPKCG").and_then(Value::as_str).unwrap_or("");
        if pool_name.is_empty() {
            return;
        }
        let Some(skills) = self.common_skill_pools.get(pool_name).cloned() else {
            return;
        };
        let tgt_spec = map.get("TargetType").or_else(|| map.get("HILNFHCPEAD"));
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                continue;
            }
            for sk in &skills {
                if sk.skill_name.is_empty() {
                    continue;
                }
                self.common_skills
                    .insert((tid.clone(), sk.skill_name.clone()), sk.clone());
            }
        }
    }

    fn exec_remap_control_skill_mapping(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let ctrl_type = map
            .get("GFNJJEFJKPD")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("ControlSkill03");
        let sk_key = map.get("IPOJMHGKIEH").and_then(Value::as_str).unwrap_or("");
        let tgt_spec = map.get("TargetType").or_else(|| map.get("HILNFHCPEAD"));
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let key = (tid, ctrl_type.to_string());
            if !sk_key.is_empty() {
                self.control_skill_mapping.insert(key, sk_key.to_string());
            } else {
                self.control_skill_mapping.remove(&key);
            }
        }
    }

    fn exec_reset_control_skill_mapping(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let reset_common = map
            .get("JHLNDMMBMJP")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !reset_common {
            return;
        }
        let tgt_spec = map.get("TargetType").or_else(|| map.get("HILNFHCPEAD"));
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let to_remove: Vec<(String, String)> = self
                .control_skill_mapping
                .iter()
                .filter(|((owner, _), sk_key)| {
                    owner == &tid && self.common_skills.contains_key(&(tid.clone(), (*sk_key).clone()))
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in to_remove {
                self.control_skill_mapping.remove(&k);
            }
        }
    }

    fn exec_auto_use_ultra_skill(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let bind_names: Vec<String> = map
            .get("BindUltraSkillNames")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let tgt_spec = map.get("Target").or_else(|| map.get("TargetType"));
        let enable = map.get("Enable").and_then(Value::as_bool).unwrap_or(true);
        if bind_names.is_empty() {
            let owner_id = ctx
                .modifier_owner_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.caster_id);
            if !owner_id.is_empty() && owner_id != "__LEVEL__" {
                let is_player_avatar = self.get_entity(owner_id).is_some_and(|e| {
                    !e.is_enemy && !e.is_battle_event && !e.is_countdown && !e.is_dummy && !e.is_memosprite
                });
                if is_player_avatar {
                    return;
                }
                if enable {
                    self.auto_use_entity_ultra_skills
                        .insert(owner_id.to_string(), tgt_spec.cloned());
                } else {
                    self.auto_use_entity_ultra_skills.remove(owner_id);
                }
            }
            return;
        }
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            if !enable {
                if let Some(cur_set) = self.auto_use_bound_ultra_skills.get_mut(&tid) {
                    for n in &bind_names {
                        cur_set.remove(n);
                    }
                    if cur_set.is_empty() {
                        self.auto_use_bound_ultra_skills.remove(&tid);
                    }
                }
            } else {
                let cur_set = self.auto_use_bound_ultra_skills.entry(tid).or_default();
                for n in &bind_names {
                    cur_set.insert(n.clone());
                }
            }
        }
    }

    pub fn find_common_skill(&self, actor_id: &str, skill_id: i32) -> Option<(String, CommonSkillDef)> {
        for ((tid, sk_name), def) in &self.common_skills {
            if tid == actor_id && def.skill_id == skill_id {
                return Some((sk_name.clone(), def.clone()));
            }
        }
        None
    }

    pub fn is_common_skill_usable(&mut self, tid: &str, def: &CommonSkillDef) -> bool {
        if def.usable_conditions.is_empty() {
            return true;
        }
        self.sync_views();
        let mut u_ctx = ExecutionContext::new(tid, &def.entry_ability);
        u_ctx.modifier_owner_id = Some(tid.to_string());
        for c in &def.usable_conditions {
            let pred = c.get("UsableCondition").unwrap_or(c);
            if pred.is_null() {
                continue;
            }
            match eval_predicate(self, Some(pred), &u_ctx) {
                Ok(true) => {}
                _ => return false,
            }
        }
        true
    }

    pub fn can_cast_common_skill(&mut self, actor_id: &str, skill_id: i32) -> bool {
        let alive = self
            .get_entity(actor_id)
            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
        if !alive {
            return false;
        }
        let Some((_sk_name, def)) = self.find_common_skill(actor_id, skill_id) else {
            return false;
        };
        self.is_common_skill_usable(actor_id, &def)
    }

    fn exec_show_battle_card_buff_selection(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let Some(groups) = map.get("SelectItemGroups").and_then(Value::as_array) else {
            return Ok(());
        };
        if groups.is_empty() {
            return Ok(());
        }
        struct CardCandidate {
            index: usize,
            light_buff_id: i64,
            dark_buff_id: i64,
            weight: f64,
        }
        let mut candidates: Vec<CardCandidate> = Vec::with_capacity(groups.len());
        for (idx, grp_val) in groups.iter().enumerate() {
            let Some(grp) = grp_val.as_object() else {
                continue;
            };
            let l_id = grp
                .get("LightSelection")
                .and_then(Value::as_object)
                .map(|m| self.eval_dynamic_value(m.get("MazeBuffID"), ctx, 0.0).round() as i64)
                .unwrap_or(0);
            let d_id = grp
                .get("DarkSelection")
                .and_then(Value::as_object)
                .map(|m| self.eval_dynamic_value(m.get("MazeBuffID"), ctx, 0.0).round() as i64)
                .unwrap_or(0);
            let weight = self.eval_dynamic_value(grp.get("AutoSelectWeight"), ctx, 0.0);
            candidates.push(CardCandidate {
                index: idx,
                light_buff_id: l_id,
                dark_buff_id: d_id,
                weight,
            });
        }
        if candidates.is_empty() {
            return Ok(());
        }
        let pick_by_weight = |slice: &[&CardCandidate]| -> usize {
            let mut best_idx = slice[0].index;
            let mut best_w = slice[0].weight;
            for c in slice.iter().skip(1) {
                if c.weight > best_w {
                    best_w = c.weight;
                    best_idx = c.index;
                }
            }
            best_idx
        };
        let chosen_idx = if !self.card_buff_confirmed_light.is_empty()
            || !self.card_buff_observed_dark.is_empty()
        {
            let av = self.current_av;
            let surviving: Vec<&CardCandidate> = candidates
                .iter()
                .filter(|c| {
                    !self
                        .card_buff_observed_dark
                        .iter()
                        .any(|&(oav, mid)| (oav - av).abs() <= 0.5 && mid == c.dark_buff_id)
                })
                .collect();
            if let Some(confirmed) = surviving.iter().find(|c| {
                self.card_buff_confirmed_light
                    .iter()
                    .any(|&(oav, mid)| (oav - av).abs() <= 0.5 && mid == c.light_buff_id)
            }) {
                confirmed.index
            } else if surviving.len() == 1 {
                surviving[0].index
            } else if !surviving.is_empty() {
                pick_by_weight(&surviving)
            } else {
                let all_refs: Vec<&CardCandidate> = candidates.iter().collect();
                pick_by_weight(&all_refs)
            }
        } else {
            let all_refs: Vec<&CardCandidate> = candidates.iter().collect();
            pick_by_weight(&all_refs)
        };

        let Some(chosen_group) = groups.get(chosen_idx).and_then(Value::as_object) else {
            return Ok(());
        };
        self.apply_card_buff_selection(chosen_group.get("LightSelection"), ctx)?;
        for (idx, grp_val) in groups.iter().enumerate() {
            if idx != chosen_idx {
                if let Some(grp) = grp_val.as_object() {
                    self.apply_card_buff_selection(grp.get("DarkSelection"), ctx)?;
                }
            }
        }
        if let Some(Value::Array(on_select)) = chosen_group.get("OnSelect") {
            if !on_select.is_empty() {
                let tasks = on_select.clone();
                self.execute_tasks(&tasks, ctx)?;
            }
        }
        Ok(())
    }

    fn apply_card_buff_selection(
        &mut self,
        sel: Option<&Value>,
        ctx: &ExecutionContext,
    ) -> Result<(), String> {
        let Some(sel_map) = sel.and_then(Value::as_object) else {
            return Ok(());
        };
        let mb_id = self
            .eval_dynamic_value(sel_map.get("MazeBuffID"), ctx, 0.0)
            .round() as i64;
        if mb_id <= 0 {
            return Ok(());
        }
        let Some(affixes) = self.maze_buff_abilities.get(&mb_id).cloned() else {
            return Ok(());
        };
        if affixes.is_empty() {
            return Ok(());
        }
        self.sync_views();
        let mut targets = if sel_map.get("UseTarget").is_some() {
            resolve_target_type(self, sel_map.get("UseTarget"), ctx)
        } else {
            Vec::new()
        };
        if targets.is_empty() {
            targets.push(if ctx.caster_id.is_empty() {
                "__LEVEL__".to_string()
            } else {
                ctx.caster_id.clone()
            });
        }
        const MAZE_BUFF_PARAM_HASHES: [i32; 5] =
            [462955996, 59671469, 1625755410, 866240523, -1862642832];
        for tid in &targets {
            for (ab_name, params) in &affixes {
                if !self.bundle.abilities.contains_key(ab_name) {
                    continue;
                }
                let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
                for (pidx, &val) in params.iter().enumerate() {
                    if pidx < MAZE_BUFF_PARAM_HASHES.len() {
                        let h = MAZE_BUFF_PARAM_HASHES[pidx];
                        init_dyn.insert(h, val);
                        self.equip_dynamics
                            .insert((tid.clone(), ab_name.clone(), h), val);
                        if tid != "__LEVEL__" {
                            self.entity_dynamics.insert((tid.clone(), h), val);
                        }
                    }
                }
                let before_uids: FxHashSet<u64> = self
                    .modifier_engine
                    .get_owner_modifier_uids(tid, None)
                    .into_iter()
                    .collect();
                let mut a_ctx = ExecutionContext::new(tid, ab_name);
                a_ctx.ability_target_ids = vec![tid.clone()];
                a_ctx.modifier_owner_id = Some(tid.clone());
                a_ctx.local_dynamics = init_dyn;
                self.added_abilities.remove(&(tid.clone(), ab_name.clone()));
                self.execute_ability(ab_name, a_ctx, "OnAdd")?;
                let after_uids = self.modifier_engine.get_owner_modifier_uids(tid, None);
                for uid in after_uids {
                    if !before_uids.contains(&uid) {
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                            if m.ability_name == *ab_name {
                                for (pidx, &val) in params.iter().enumerate() {
                                    if pidx < MAZE_BUFF_PARAM_HASHES.len() {
                                        m.dynamic_values
                                            .insert(MAZE_BUFF_PARAM_HASHES[pidx], val);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Grant a named modifier to `owner_id` from `caster_id` with full VM lifecycle.
    pub fn grant_modifier_simple(
        &mut self,
        owner_id: &str,
        caster_id: &str,
        mod_name: &str,
    ) -> Result<Option<u64>, String> {
        let ctx = ExecutionContext::new(caster_id.to_string(), "");
        self.add_modifier_with_lifecycle(
            owner_id,
            mod_name,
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
    }

    fn capture_caster_snapshot(
        &mut self,
        caster_id: &str,
        use_snapshot_entity: bool,
    ) -> Option<crate::vm::modifier_engine::CasterSnapshot> {
        if caster_id.is_empty() || caster_id == "__LEVEL__" {
            return None;
        }
        let (
            level,
            is_enemy,
            element,
            base_elem_dmg_boost,
            base_atk,
            base_hp,
            base_def,
            base_speed,
            current_hp,
            is_memosprite,
            master_name,
            ent_base_atk,
            ent_base_max_hp,
            ent_base_def,
            ent_base_speed,
            ent_base_crit_rate,
            ent_base_crit_dmg,
            ent_base_dmg_boost,
            ent_base_break_effect,
            ent_base_elation,
        ) = {
            let ent = self.get_entity(caster_id)?;
            (
                ent.level,
                ent.is_enemy,
                ent.element.clone(),
                ent.base_elem_dmg_boost,
                if ent.base_white_atk > 0.0 {
                    ent.base_white_atk
                } else {
                    ent.base_atk
                },
                if ent.base_white_hp > 0.0 {
                    ent.base_white_hp
                } else {
                    ent.base_max_hp
                },
                if ent.base_white_def > 0.0 {
                    ent.base_white_def
                } else {
                    ent.base_def
                },
                if ent.base_white_speed > 0.0 {
                    ent.base_white_speed
                } else {
                    ent.base_speed
                },
                ent.current_hp,
                ent.is_memosprite,
                ent.master_name.clone(),
                ent.base_atk,
                ent.base_max_hp,
                ent.base_def,
                ent.base_speed,
                ent.base_crit_rate,
                ent.base_crit_dmg,
                ent.base_dmg_boost,
                ent.base_break_effect,
                ent.base_elation,
            )
        };
        if use_snapshot_entity {
            let atk = self.calculate_entity_stat(caster_id, StatType::AtkBase, false, None);
            let max_hp =
                self.calculate_entity_stat(caster_id, StatType::MaxHpPercent, false, None);
            let def = self.calculate_entity_stat(caster_id, StatType::Def, false, None);
            let speed = self.calculate_entity_stat(caster_id, StatType::Speed, false, None);
            let crit_rate =
                self.calculate_entity_stat(caster_id, StatType::CritRate, false, None);
            let crit_dmg =
                self.calculate_entity_stat(caster_id, StatType::CritDmg, false, None);
            let dmg_boost =
                self.calculate_entity_stat(caster_id, StatType::DmgBoost, false, None);
            let res_pen =
                self.calculate_entity_stat(caster_id, StatType::ResPen, false, None);
            let def_ignore = self.calculate_entity_stat(
                caster_id,
                StatType::DefShred,
                false,
                Some(StatusCategory::Buff),
            );
            let mut break_effect =
                self.calculate_entity_stat(caster_id, StatType::BreakEffect, false, None);
            if is_memosprite {
                if let Some(mname) = master_name.as_deref() {
                    let master_be = self.calculate_entity_stat(
                        mname,
                        StatType::BreakEffect,
                        false,
                        None,
                    );
                    break_effect = break_effect.max(master_be);
                }
            }
            let elation =
                self.calculate_entity_stat(caster_id, StatType::Elation, false, None);
            let elation_extra =
                self.calculate_entity_stat(caster_id, StatType::ElationExtra, false, None);
            Some(crate::vm::modifier_engine::CasterSnapshot {
                caster_id: caster_id.to_string(),
                level,
                is_enemy,
                element,
                base_elem_dmg_boost,
                use_snapshot_entity: true,
                atk,
                base_atk,
                max_hp,
                base_hp,
                current_hp,
                def,
                base_def,
                speed,
                base_speed,
                crit_rate,
                crit_dmg,
                dmg_boost,
                res_pen,
                def_ignore,
                break_effect,
                elation,
                elation_extra,
            })
        } else {
            Some(crate::vm::modifier_engine::CasterSnapshot {
                caster_id: caster_id.to_string(),
                level,
                is_enemy,
                element,
                base_elem_dmg_boost,
                use_snapshot_entity: false,
                atk: ent_base_atk,
                base_atk,
                max_hp: ent_base_max_hp,
                base_hp,
                current_hp,
                def: ent_base_def,
                base_def,
                speed: ent_base_speed,
                base_speed,
                crit_rate: ent_base_crit_rate,
                crit_dmg: ent_base_crit_dmg,
                dmg_boost: ent_base_dmg_boost,
                res_pen: 0.0,
                def_ignore: 0.0,
                break_effect: ent_base_break_effect,
                elation: ent_base_elation,
                elation_extra: 0.0,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_modifier_with_lifecycle(
        &mut self,
        owner_id: &str,
        mod_name: &str,
        ref_name: &str,
        life_time: Option<f64>,
        count: Option<i32>,
        max_layer: Option<i32>,
        is_layer_add: bool,
        halo_parent_uid: Option<u64>,
        is_halo: bool,
        resolved_dyn: FxHashMap<i32, f64>,
        custom_strings: FxHashMap<String, String>,
        ctx: &ExecutionContext,
    ) -> Result<Option<u64>, String> {
        let cur_turn_ent = self.current_turn_entity.clone();
        let cur_turn_id = self.current_turn_id;
        let mut hash_cache = FxHashMap::default();
        if let Some(td) = &ctx.template_dynamics {
            for (&k, &v) in td {
                hash_cache.insert(k, v);
            }
        }
        for (&k, &v) in &ctx.local_dynamics {
            hash_cache.entry(k).or_insert(v);
        }
        let mut parent_ab = String::new();
        if let Some(puid) = ctx.modifier_uid {
            if let Some(pm) = self.modifier_engine.get_modifier(puid) {
                for (&k, &v) in &pm.dynamic_values {
                    hash_cache.entry(k).or_insert(v);
                }
                parent_ab = pm.ability_name.clone();
            }
        }
        let eff_ab = if !ctx.ability_name.is_empty() {
            ctx.ability_name.as_str()
        } else {
            parent_ab.as_str()
        };
        let master_opt = self
            .get_entity(&ctx.caster_id)
            .and_then(|e| e.master_name.clone());
        if !eff_ab.is_empty() {
            for ((eid, ab, k), &v) in &self.equip_dynamics {
                if ab == eff_ab
                    && (eid == owner_id
                        || eid == &ctx.caster_id
                        || master_opt.as_deref() == Some(eid.as_str()))
                {
                    hash_cache.entry(*k).or_insert(v);
                }
            }
        }
        for ((eid, k), &v) in &self.entity_dynamics {
            if eid == &ctx.caster_id
                || eid == owner_id
                || master_opt.as_deref() == Some(eid.as_str())
                || eid == "__LEVEL__"
            {
                hash_cache.entry(*k).or_insert(v);
            }
        }
        let old_max = self.calculate_entity_stat(owner_id, StatType::MaxHpPercent, false, None);
        let outcome = self.modifier_engine.add_modifier(
            &self.bundle,
            AddModifierParams {
                owner_id,
                caster_id: &ctx.caster_id,
                mod_name,
                ability_name: &ctx.ability_name,
                reference_mod_name: ref_name,
                life_time,
                count,
                max_layer,
                halo_parent_uid,
                resolved_dynamics: resolved_dyn,
                custom_strings,
                is_layer_add,
                current_turn_entity: cur_turn_ent.as_deref(),
                current_turn_id: cur_turn_id,
            },
            |h| hash_cache.get(&h).copied().unwrap_or(0.0),
        );
        let Some(out) = outcome else {
            return Ok(None);
        };
        if out.skipped_unique {
            return Ok(Some(out.uid));
        }
        if is_halo {
            self.modifier_engine.set_modifier_is_halo(out.uid, true);
        }
        let use_snap_entity = self
            .modifier_engine
            .get_modifier(out.uid)
            .and_then(|m| {
                self.bundle
                    .lookup_modifier_with_ref(&m.name, &m.reference_mod_name, &m.ability_name)
            })
            .map(|d| d.use_snapshot_entity)
            .unwrap_or(false);
        if let Some(snap) = self.capture_caster_snapshot(&ctx.caster_id, use_snap_entity) {
            self.modifier_engine.set_caster_snapshot(out.uid, snap);
        }
        let mut cb_ctx = ctx.clone();
        cb_ctx.modifier_owner_id = Some(owner_id.to_string());
        cb_ctx.modifier_uid = Some(out.uid);
        let inserted_defer = self.deferred_hp_sync_uids.insert(out.uid);
        if out.is_transient_replace_dip {
            if let Some((dip_owner, saved_props, saved_conv)) = self
                .modifier_engine
                .take_modifier_props_for_transient_dip(out.uid)
            {
                let dip_res = self.check_property_changes_immediate(Some(&dip_owner));
                self.modifier_engine
                    .restore_modifier_props_after_transient_dip(out.uid, saved_props, saved_conv);
                dip_res?;
            }
        }
        self.apc_defer_depth += 1;
        let add_body_res = (|| -> Result<(), String> {
            if out.is_new {
                self.dispatch_single_modifier_event(out.uid, "OnCreate", &mut cb_ctx)?;
                self.dispatch_single_modifier_event(out.uid, "OnAdded", &mut cb_ctx)?;
            } else {
                self.dispatch_single_modifier_event(out.uid, "OnRefresh", &mut cb_ctx)?;
            }
            self.modifier_engine.reset_properties_for_on_stack(
                &self.bundle,
                out.uid,
                |h| hash_cache.get(&h).copied().unwrap_or(0.0),
            );
            self.dispatch_single_modifier_event(out.uid, "OnStack", &mut cb_ctx)?;
            if inserted_defer {
                self.deferred_hp_sync_uids.remove(&out.uid);
            }
            self.sync_entity_hp_after_max_hp_change(owner_id, old_max, false);
            if self
                .modifier_engine
                .get_modifier(out.uid)
                .is_some_and(|m| m.properties.contains_key("DirtyHPRatio"))
            {
                self.recompute_dirty_hp_ratio(owner_id)?;
            }
            if let Some(spd_ov) = self
                .modifier_engine
                .get_modifier(out.uid)
                .and_then(|m| m.properties.get("SpeedOverride").copied())
            {
                self.apply_speed_override_side_effect(owner_id, spd_ov);
            }
            if self
                .modifier_engine
                .get_modifier(out.uid)
                .is_some_and(|m| m.properties.contains_key("BaseSpeed"))
            {
                self.recompute_countdown_base_speed(owner_id);
            }
            if self.modifier_engine.get_modifier(out.uid).is_some_and(|m| {
                m.properties
                    .keys()
                    .any(|k| super::modifier_engine::element_resistance_delta_prop(k).is_some())
            }) {
                self.recompute_entity_damage_res(owner_id);
            }
            if let Some((m_name, m_flags, m_status, m_caster)) = self
                .modifier_engine
                .get_modifier(out.uid)
                .map(|m| {
                    (
                        m.name.clone(),
                        m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                        m.status_type.clone(),
                        m.caster_id.clone(),
                    )
                })
            {
                if m_status == "Debuff" {
                    self.debuff_stack_diag.push((
                        self.current_av,
                        owner_id.to_string(),
                        m_name.clone(),
                        m_caster.clone(),
                    ));
                }
                let mut lc_ctx = ExecutionContext::new(&m_caster, &ctx.ability_name);
                lc_ctx.param_entity_id = Some(owner_id.to_string());
                lc_ctx.param_entity2_id = Some(m_caster.clone());
                lc_ctx.callback_modifier_name = m_name;
                lc_ctx.callback_behavior_flags = m_flags;
                lc_ctx.callback_status_type = m_status;
                lc_ctx.callback_modifier_uid = Some(out.uid);
                if out.is_new && !out.replaced_existing {
                    self.dispatch_event_ex("OnModifierAdd", Some(owner_id), None, &mut lc_ctx)?;
                    self.dispatch_event_ex("OnListenModifierAdd", None, None, &mut lc_ctx)?;
                }
                self.dispatch_event_ex("OnModifierOnStack", Some(owner_id), Some(out.uid), &mut lc_ctx)?;
                self.dispatch_event_ex("OnListenModifierOnStack", None, Some(out.uid), &mut lc_ctx)?;
                if !m_caster.is_empty() {
                    self.dispatch_event_ex("OnAddModifierSuc", Some(&m_caster), Some(out.uid), &mut lc_ctx)?;
                }
            }
            self.dirty_apc_entities.insert(owner_id.to_string());
            Ok(())
        })();
        if inserted_defer {
            self.deferred_hp_sync_uids.remove(&out.uid);
        }
        self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
        add_body_res?;
        if self.apc_defer_depth == 0 || out.is_transient_replace_dip {
            self.flush_dirty_apc()?;
        }
        self.attach_sub_modifiers(out.uid, mod_name, ref_name, &cb_ctx)?;
        if out.is_new {
            self.init_dynamic_value_ranges(out.uid)?;
        }
        Ok(Some(out.uid))
    }

    pub fn destroy_modifier_with_lifecycle(&mut self, uid: u64) -> Result<(), String> {
        let Some((
            owner_id,
            caster_id,
            mod_name,
            ab_name,
            flags,
            status_type,
            child_uids,
            attached_departed,
            attached_departed_targets,
            attached_unselectable,
            attached_unselectable_targets,
            attached_unselectable_team_entries,
            enabled_negative_hp,
            enabled_negative_hp_targets,
            applied_lock_action_delay,
            stacked_weakness_targets,
            weak_res_targets,
            status_res_targets,
            had_shield,
            has_res_delta_prop,
            stacked_red_stance,
        )) = self.modifier_engine.get_modifier(uid).map(|m| {
            (
                m.owner_id.clone(),
                m.caster_id.clone(),
                m.name.clone(),
                m.ability_name.clone(),
                m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                m.status_type.clone(),
                m.sub_modifier_links
                    .iter()
                    .map(|(_, _, cuid)| *cuid)
                    .collect::<Vec<_>>(),
                m.attached_departed,
                m.attached_departed_targets.iter().cloned().collect::<Vec<_>>(),
                m.attached_unselectable,
                m.attached_unselectable_targets
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                m.attached_unselectable_team_entries.clone(),
                m.enabled_negative_hp,
                m.enabled_negative_hp_targets.iter().cloned().collect::<Vec<_>>(),
                m.applied_lock_action_delay,
                m.stacked_weaknesses.keys().cloned().collect::<Vec<_>>(),
                m.weak_resistance_deltas.keys().cloned().collect::<Vec<_>>(),
                m.stacked_status_resistance.keys().cloned().collect::<Vec<_>>(),
                m.shield_value > 0.0,
                m.properties
                    .keys()
                    .any(|k| super::modifier_engine::element_resistance_delta_prop(k).is_some()),
                m.stacked_red_stance,
            )
        })
        else {
            return Ok(());
        };
        if self
            .modifier_engine
            .get_modifier(uid)
            .is_some_and(|m| m.destroyed || m.stats_detached)
        {
            return Ok(());
        }
        let ref_name = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| m.reference_mod_name.clone())
            .unwrap_or_default();
        let on_destroy_tasks: Vec<Vec<Value>> = self
            .bundle
            .lookup_modifier_with_ref(&mod_name, &ref_name, &ab_name)
            .and_then(|def| def.callbacks_by_event.get("OnDestroy"))
            .map(|cbs| cbs.iter().map(|c| c.tasks.clone()).collect())
            .unwrap_or_default();
        if !on_destroy_tasks.is_empty() {
            let custom_strings = self
                .modifier_engine
                .get_modifier_mut(uid)
                .map(|m| {
                    m.stats_detached = true;
                    m.custom_strings.clone()
                })
                .unwrap_or_default();
            let mut d_ctx = ExecutionContext::new(&caster_id, &ab_name);
            d_ctx.modifier_owner_id = Some(owner_id.clone());
            d_ctx.modifier_uid = Some(uid);
            d_ctx.custom_strings = custom_strings;
            for tasks in on_destroy_tasks {
                self.execute_tasks(&tasks, &mut d_ctx)?;
            }
        }
        for child_uid in child_uids {
            if child_uid != uid {
                self.destroy_modifier_with_lifecycle(child_uid)?;
            }
        }
        // Cascade AdditionConfig.DependencyOnRemove via full lifecycle so OnDestroy,
        // damage_res/weakness recomputation, and OnModifierRemove run on dependent modifiers.
        let has_other_same = self
            .modifier_engine
            .get_owner_modifier_uids(&owner_id, Some(&mod_name))
            .into_iter()
            .any(|u| {
                u != uid
                    && self
                        .modifier_engine
                        .get_modifier(u)
                        .is_some_and(|m| !m.destroyed && !m.stats_detached)
            });
        if !has_other_same {
            let dep_uids: Vec<u64> = self
                .modifier_engine
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .filter(|&u| {
                    u != uid
                        && self.modifier_engine.get_modifier(u).is_some_and(|dm| {
                            !dm.destroyed
                                && !dm.stats_detached
                                && dm.dependency_on_remove.as_deref() == Some(mod_name.as_str())
                        })
                })
                .collect();
            for du in dep_uids {
                self.destroy_modifier_with_lifecycle(du)?;
            }
        }
        let (had_dirty_hp, had_base_speed, saved_single_block_tdr) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| (
                m.properties.contains_key("DirtyHPRatio"),
                m.properties.contains_key("BaseSpeed"),
                m.saved_toughness_dmg_reduction,
            ))
            .unwrap_or((false, false, None));
        let old_max = self.calculate_entity_stat(&owner_id, StatType::MaxHpPercent, false, None);
        self.modifier_engine.destroy_modifier(&self.bundle, uid);
        if owner_id != "__LEVEL__" && flags.iter().any(|f| f == "SingleBlock") {
            let has_other_lock = self
                .modifier_engine
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .any(|u| {
                    u != uid
                        && self.modifier_engine.get_modifier(u).is_some_and(|m| {
                            !m.destroyed
                                && (m.behavior_flags.contains("MuteBreak")
                                    || m.behavior_flags.contains("SingleBlock"))
                        })
                });
            if let Some(e) = self.get_entity_mut(&owner_id) {
                e.barrier_guarded = false;
                if !has_other_lock {
                    e.toughness_locked = false;
                }
                if let Some(s_tdr) = saved_single_block_tdr {
                    e.toughness_dmg_reduction = s_tdr;
                }
            }
        }
        let mod_lock_key = format!("__lock_hp_mod_{}", uid);
        for e in &mut self.entities {
            e.locked_hp_thresholds.remove(&mod_lock_key);
        }
        if attached_departed && !attached_departed_targets.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for tid in attached_departed_targets {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.attached_departed && m.attached_departed_targets.contains(&tid)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.static_departed {
                            e.is_departed = false;
                            if e.distance_remaining >= 1e11 {
                                if let Some(saved) = e.saved_distance_before_departed.take() {
                                    e.distance_remaining = saved;
                                }
                            }
                        }
                    }
                }
            }
        }
        if attached_unselectable && !attached_unselectable_targets.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for tid in attached_unselectable_targets {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.attached_unselectable && m.attached_unselectable_targets.contains(&tid)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.static_unselectable {
                            e.is_unselectable = false;
                        }
                    }
                }
            }
        }
        if !attached_unselectable_team_entries.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for (tid, team) in attached_unselectable_team_entries {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.attached_unselectable_team_entries
                            .iter()
                            .any(|(mtid, mteam)| mtid == &tid && mteam == &team)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.static_unselectable_by_teams.contains(&team) {
                            e.unselectable_by_teams.remove(&team);
                        }
                    }
                }
            }
        }
        if enabled_negative_hp && !enabled_negative_hp_targets.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for tid in enabled_negative_hp_targets {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.enabled_negative_hp && m.enabled_negative_hp_targets.contains(&tid)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.negative_hp_enabled = false;
                    }
                }
            }
        }
        if applied_lock_action_delay {
            let still_locked = self
                .modifier_engine
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .any(|luid| {
                    self.modifier_engine
                        .get_modifier(luid)
                        .is_some_and(|m| !m.destroyed && m.applied_lock_action_delay)
                });
            if !still_locked {
                if let Some(e) = self.get_entity_mut(&owner_id) {
                    e.action_delay_locked = false;
                    e.action_delay_lock_whitelist.clear();
                }
            }
        }
        for tid in &stacked_weakness_targets {
            self.recompute_entity_weaknesses(tid, true);
        }
        for tid in &weak_res_targets {
            self.recompute_entity_damage_res(tid);
        }
        if has_res_delta_prop && !weak_res_targets.contains(&owner_id) {
            self.recompute_entity_damage_res(&owner_id);
        }
        if had_dirty_hp {
            self.recompute_dirty_hp_ratio(&owner_id)?;
        }
        if had_base_speed {
            self.recompute_countdown_base_speed(&owner_id);
        }
        for tid in &status_res_targets {
            self.recompute_entity_debuff_resist(tid);
        }
        if had_shield {
            self.sync_entity_shield(&owner_id);
        }
        if stacked_red_stance.0 > 0.0 || stacked_red_stance.1 > 0 {
            if let Some(e) = self.get_entity_mut(&owner_id) {
                e.max_red_stance = (e.max_red_stance - stacked_red_stance.0).max(0.0);
                e.base_red_stance_count = (e.base_red_stance_count - stacked_red_stance.1).max(0);
                e.red_stance_count = e.red_stance_count.min(e.base_red_stance_count);
                if e.max_red_stance <= 0.0 {
                    e.current_red_stance = 0.0;
                    e.red_stance_active = false;
                } else {
                    e.current_red_stance = e.current_red_stance.min(e.max_red_stance);
                }
            }
        }
        self.sync_entity_hp_after_max_hp_change(&owner_id, old_max, true);
        let mut rem_ctx = ExecutionContext::new(&caster_id, &ab_name);
        rem_ctx.param_entity_id = Some(owner_id.clone());
        rem_ctx.param_entity2_id = Some(caster_id);
        rem_ctx.callback_modifier_name = mod_name;
        rem_ctx.callback_behavior_flags = flags;
        rem_ctx.callback_status_type = status_type;
        rem_ctx.callback_modifier_uid = Some(uid);
        self.dispatch_event_ex("OnModifierRemove", Some(&owner_id), None, &mut rem_ctx)?;
        self.dispatch_event_ex("OnListenModifierRemove", None, None, &mut rem_ctx)?;
        self.check_property_changes(Some(&owner_id))?;
        Ok(())
    }

    pub fn tick_life_step_with_lifecycle(
        &mut self,
        moment: &str,
        actor_id: &str,
    ) -> Result<(), String> {
        let expired = self.modifier_engine.collect_expired_life_step(
            moment,
            actor_id,
            self.current_turn_id,
        );
        for uid in expired {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        Ok(())
    }

    fn destroy_all_modifiers_with_lifecycle(&mut self, owner_id: &str) -> Result<(), String> {
        let own_uids = self.modifier_engine.get_owner_modifier_uids(owner_id, None);
        for uid in own_uids {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        let caster_bound: Vec<u64> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter(|&uid| {
                self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                    m.caster_id == owner_id && m.behavior_flags.contains("RemoveWhenCasterDead")
                })
            })
            .collect();
        for uid in caster_bound {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        self.added_abilities.retain(|(owner, _)| owner != owner_id);
        Ok(())
    }

    pub fn strip_for_deathrattle_with_lifecycle(&mut self, owner_id: &str) -> Result<(), String> {
        if self
            .modifier_engine
            .has_behavior_flag(owner_id, "KeepAllModifierOnDeathRattle", None)
        {
            return Ok(());
        }
        let to_strip: Vec<u64> = self
            .modifier_engine
            .get_owner_modifier_uids(owner_id, None)
            .into_iter()
            .filter(|&u| {
                self.modifier_engine.get_modifier(u).is_some_and(|m| {
                    !m.behavior_flags.contains("KeepOnDeathrattle")
                        && !m.behavior_flags.contains("Deathrattle")
                })
            })
            .collect();
        for uid in to_strip {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        if let Some(e) = self.get_entity_mut(owner_id) {
            e.deathrattle_stripped = true;
        }
        Ok(())
    }

    pub fn count_pending_actions(&self, actor_id: &str, ability_name: &str) -> usize {
        self.scheduler.count_pending_actions(actor_id, ability_name)
            + self
                .pending_inserts
                .iter()
                .filter(|p| p.actor_id == actor_id && p.ability_name == ability_name)
                .count()
            + self
                .pending_insert_actions
                .iter()
                .filter(|p| p.actor_id == actor_id && p.name == ability_name)
                .count()
    }

    pub fn has_pending_elation_insert(&self) -> bool {
        if self.scheduler.has_pending_elation_insert() || !self.pending_elation_starts.is_empty() {
            return true;
        }
        self.pending_inserts.iter().any(|ins| {
            crate::priority_table::is_elation_skill_priority_key(
                Some(ins.priority_key.as_str()),
                Some(&self.scheduler.priority_overrides),
            )
        })
    }

    pub fn has_pending_non_limbo_insert(&self, actor_id: &str) -> bool {
        // Single source of truth: only inserts already committed to `ActionScheduler`
        // (from prior attacks/events) defer kill finalization. Inserts emitted inside the
        // current attack's `OnAfterBeingAttacked` (still buffered in `self.pending_inserts`)
        // must NOT defer a death that occurred during the killing attack itself.
        self.scheduler.has_pending_non_limbo_insert(actor_id)
    }

    pub fn abort_pending_actions(
        &mut self,
        actor_ids: Option<&[String]>,
        ability_name: &str,
    ) -> Result<usize, String> {
        if ability_name.is_empty() {
            return Ok(0);
        }
        let mut removed = self.scheduler.abort_pending_actions(actor_ids, ability_name);
        let before = self.pending_inserts.len();
        self.pending_inserts.retain(|ins| {
            !(ins.ability_name == ability_name
                && match actor_ids {
                    None => true,
                    Some(ids) => ids.iter().any(|aid| aid == &ins.actor_id),
                })
        });
        removed += before - self.pending_inserts.len();
        if removed > 0 {
            let deferred_names: Vec<String> = self
                .entities
                .iter()
                .filter(|e| !e.deferred_insert_death_killer.is_empty())
                .map(|e| e.name.clone())
                .collect();
            for name in deferred_names {
                if !self.has_pending_non_limbo_insert(&name) {
                    self.finalize_deferred_insert_death(&name)?;
                }
            }
        }
        Ok(removed)
    }

    pub fn defer_insert_death_if_needed(&mut self, tid: &str, killer_id: &str) -> bool {
        let (is_enemy, in_limbo, already_deferred) = match self.get_entity(tid) {
            Some(e) => (
                e.is_enemy,
                e.in_deathrattle_limbo,
                !e.deferred_insert_death_killer.is_empty(),
            ),
            None => return false,
        };
        if !is_enemy || in_limbo {
            return false;
        }
        let has_elation = self.has_pending_elation_insert();
        let has_non_limbo = self.has_pending_non_limbo_insert(tid);
        let do_defer = already_deferred || (!has_elation && has_non_limbo);
        if has_non_limbo || already_deferred {
            let mut qparts: Vec<String> = Vec::new();
            for it in &self.scheduler.staging_intents {
                qparts.push(format!("stg:{}:{:?}", it.name, it.priority_key));
            }
            for it in &self.scheduler.immediate_queue {
                qparts.push(format!("imm:{}:{:?}", it.name, it.priority_key));
            }
            for it in &self.scheduler.reserved_queue {
                qparts.push(format!("res:{}:{:?}", it.name, it.priority_key));
            }
            for ins in &self.pending_inserts {
                qparts.push(format!("pins:{}:{}", ins.ability_name, ins.priority_key));
            }
            let qsum = format!("in_el={} [{}]", self.in_elation_time, qparts.join(", "));
            self.defer_kill_diag.push((
                self.current_av,
                tid.to_string(),
                killer_id.to_string(),
                has_elation,
                do_defer,
                qsum,
            ));
        }
        if do_defer {
            if !already_deferred {
                if let Some(e) = self.get_entity_mut(tid) {
                    e.deferred_insert_death_killer = if killer_id.is_empty() {
                        "__LEVEL__".to_string()
                    } else {
                        killer_id.to_string()
                    };
                }
            }
            return true;
        }
        false
    }

    pub fn dispatch_listen_die_once(&mut self, dead_tid: &str, killer_id: &str) -> Result<(), String> {
        if let Some(e) = self.get_entity(dead_tid) {
            if e.listen_die_dispatched {
                return Ok(());
            }
        }
        if let Some(e) = self.get_entity_mut(dead_tid) {
            e.listen_die_dispatched = true;
        }
        let (dead_is_enemy, dead_is_memosprite, dead_master) = self
            .get_entity(dead_tid)
            .map(|e| (e.is_enemy, e.is_memosprite, e.master_name.clone().unwrap_or_default()))
            .unwrap_or((false, false, String::new()));
        let griffin_mod = "MMonster_W4_Griffin_00_Debuff_Avatar_Status";
        if dead_is_memosprite {
            if self.modifier_engine.has_modifier(dead_tid, griffin_mod, None) {
                let mut td_ctx = ExecutionContext::new(dead_tid, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(dead_tid), &mut td_ctx)?;
            } else if !dead_master.is_empty()
                && self.modifier_engine.has_modifier(&dead_master, griffin_mod, None)
            {
                let mut td_ctx = ExecutionContext::new(&dead_master, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(&dead_master), &mut td_ctx)?;
            }
        } else if dead_is_enemy {
            let griffin_mod = "MMonster_W4_Griffin_00_Debuff_Avatar_Status";
            let killer_info = if !killer_id.is_empty() {
                self.get_entity(killer_id)
                    .map(|e| (e.is_enemy, e.current_hp > 0.0 || e.is_infinite_hp))
            } else {
                None
            };
            let killer_has_griffin = !killer_id.is_empty()
                && self.modifier_engine.has_modifier(killer_id, griffin_mod, None);
            if killer_info.is_some() && killer_has_griffin {
                let mut td_ctx = ExecutionContext::new(killer_id, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(killer_id), &mut td_ctx)?;
            } else if matches!(killer_info, Some((true, _))) {
                let mut td_ctx = ExecutionContext::new(killer_id, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(killer_id), &mut td_ctx)?;
            } else {
                if matches!(killer_info, Some((_, true))) {
                    let mut td_ctx = ExecutionContext::new(killer_id, "");
                    td_ctx.param_entity_id = Some(dead_tid.to_string());
                    self.dispatch_event("OnTriggerDeath", Some(killer_id), &mut td_ctx)?;
                }
                let fallback_ally = self
                    .entities
                    .iter()
                    .find(|e| {
                        !e.is_enemy
                            && e.current_hp > 0.0
                            && self.modifier_engine.has_modifier(&e.name, griffin_mod, None)
                    })
                    .map(|e| e.name.clone());
                if let Some(ally_name) = fallback_ally {
                    let mut td_ctx = ExecutionContext::new(&ally_name, "");
                    td_ctx.param_entity_id = Some(dead_tid.to_string());
                    self.dispatch_event("OnTriggerDeath", Some(&ally_name), &mut td_ctx)?;
                }
            }
        }
        let mut die_ctx = ExecutionContext::new(dead_tid, "");
        die_ctx.param_entity_id = Some(dead_tid.to_string());
        die_ctx.param_entity2_id = Some(killer_id.to_string());
        self.dispatch_event("OnListenCharacterDie", None, &mut die_ctx)
    }

    pub fn finalize_deferred_insert_death(&mut self, tid: &str) -> Result<(), String> {
        let killer_id = match self.get_entity(tid) {
            Some(e) if !e.deferred_insert_death_killer.is_empty() => {
                e.deferred_insert_death_killer.clone()
            }
            _ => return Ok(()),
        };
        if self.has_pending_non_limbo_insert(tid) {
            return Ok(());
        }
        if let Some(e) = self.get_entity_mut(tid) {
            e.deferred_insert_death_killer.clear();
            if e.current_hp > 0.0 || e.is_infinite_hp {
                return Ok(());
            }
        }
        if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
            self.pending_dying_entities.push((tid.to_string(), killer_id));
        }
        let mut finalized_dead: Vec<String> = Vec::new();
        self.drain_dying_entities(&mut finalized_dead)?;
        for dead_tid in finalized_dead {
            let still_dead = self
                .get_entity(&dead_tid)
                .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
            if still_dead {
                self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
            }
        }
        Ok(())
    }

    pub fn finalize_limbo_entity(&mut self, tid: &str) -> Result<(), String> {
        let (was_deferred_die, killer_id, is_memosprite) = if let Some(e) = self.get_entity_mut(tid) {
            let wd = e.deferred_listen_die;
            let kl = std::mem::take(&mut e.deferred_listen_die_killer);
            let is_ms = e.is_memosprite;
            e.deferred_listen_die = false;
            e.current_hp = 0.0;
            e.in_deathrattle_limbo = false;
            e.elation_insert_limbo = false;
            e.die_immediately_after_deathrattle = false;
            e.pending_deathrattle_actions = 0;
            e.locked_hp_thresholds.clear();
            (wd, kl, is_ms)
        } else {
            (false, String::new(), false)
        };
        if was_deferred_die {
            self.dispatch_listen_die_once(tid, &killer_id)?;
        }
        self.destroy_all_modifiers_with_lifecycle(tid)?;
        if is_memosprite && self.current_turn_entity.as_deref() == Some(tid) {
            self.current_turn_entity = None;
        }
        Ok(())
    }

    /// Recompute an entity's effective weakness list and toughness lock from its base weaknesses
    /// and all active modifiers' `stacked_weaknesses` declarations (matches Python `ModifierEngine.recompute_entity_weaknesses`).
    pub fn recompute_entity_weaknesses(&mut self, entity_id: &str, unlock_if_unprotected: bool) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let base_weaknesses: Vec<String> = {
            let Some(e) = self.get_entity_mut(entity_id) else {
                return;
            };
            if e.base_weaknesses.is_none() {
                e.base_weaknesses = Some(e.weaknesses.clone());
            }
            e.base_weaknesses.clone().unwrap_or_default()
        };
        let mut cur = base_weaknesses;
        let mut mods: Vec<(u64, Vec<(String, Vec<String>)>)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed {
                    return None;
                }
                let ops = m.stacked_weaknesses.get(entity_id)?;
                Some((m.spawn_order, ops.clone()))
            })
            .collect();
        mods.sort_by_key(|(so, _)| *so);
        let mut has_protected: Option<bool> = None;
        let mut protected_elems: FxHashSet<String> = FxHashSet::default();
        for (_, ops) in mods {
            for (op, elems) in ops {
                match op.as_str() {
                    "Override" => {
                        cur = elems;
                    }
                    "Attach" | "Add" => {
                        for el in elems {
                            if !cur.contains(&el) {
                                cur.push(el);
                            }
                        }
                    }
                    "Remove" | "Clear" | "ClearAttach" => {
                        cur.retain(|el| !elems.contains(el));
                    }
                    "Protected" => {
                        has_protected = Some(true);
                        for el in elems {
                            protected_elems.insert(el);
                        }
                    }
                    "ClearProtected" => {
                        has_protected = Some(false);
                        if elems.is_empty() {
                            protected_elems.clear();
                        } else {
                            for el in &elems {
                                protected_elems.remove(el);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let has_flag_lock = self
            .modifier_engine
            .get_owner_modifier_uids(entity_id, None)
            .into_iter()
            .any(|uid| {
                self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                    !m.destroyed
                        && (m.behavior_flags.contains("MuteBreak")
                            || m.behavior_flags.contains("SingleBlock"))
                })
            });
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.weaknesses = cur;
            e.protected_weaknesses = protected_elems;
            if has_protected == Some(true) {
                e.toughness_locked = true;
            } else if has_protected == Some(false) || unlock_if_unprotected {
                if !has_flag_lock {
                    e.toughness_locked = false;
                }
            }
        }
    }

    /// Recompute an entity's elemental `damage_res` from its base `damage_res`,
    /// all active modifiers' `weak_resistance_deltas`, and owner `*ResistanceDelta` properties.
    #[inline(never)]
    pub fn recompute_dirty_hp_ratio(&mut self, owner_id: &str) -> Result<(), String> {
        let Some((is_enemy, old_hp)) = self
            .get_entity(owner_id)
            .map(|e| (e.is_enemy, e.current_hp))
        else {
            return Ok(());
        };
        if !is_enemy && self.modifier_engine.has_behavior_flag(owner_id, "ImmuneDebuff", None) {
            return Ok(());
        }
        let total_dirty = self
            .modifier_engine
            .get_modifier_property_sum(owner_id, "DirtyHPRatio");
        let cap_ratio = if is_enemy { 1.0 } else { 0.50 };
        let new_lock = total_dirty.clamp(0.0, cap_ratio);
        let max_hp = self.calculate_entity_stat(owner_id, StatType::MaxHpPercent, false, None);
        let mut enemy_clamped = false;
        if let Some(e) = self.get_entity_mut(owner_id) {
            e.hp_lock_ratio = new_lock;
            if !is_enemy {
                e.clamp_hp(max_hp);
            } else if old_hp > 1.0 {
                let cap = e.effective_hp_cap(max_hp).max(1.0);
                if e.current_hp > cap {
                    e.current_hp = cap;
                    enemy_clamped = true;
                }
            }
        }
        if enemy_clamped {
            self.sync_hp_shared_subtargets(owner_id);
        }
        if !is_enemy {
            let new_hp = self
                .get_entity(owner_id)
                .map(|e| e.current_hp)
                .unwrap_or(old_hp);
            let lost = old_hp - new_hp;
            if lost > 1e-6 {
                self.emit_hp_change(owner_id, -lost, None, "", false)?;
            }
        }
        Ok(())
    }

    pub fn apply_speed_override_side_effect(&mut self, owner_id: &str, val: f64) {
        if owner_id.is_empty() || owner_id == "__LEVEL__" || owner_id == "__LIGHT_TEAM__" {
            return;
        }
        if val.abs() < 1e-12 {
            return;
        }
        if let Some(e) = self.get_entity_mut(owner_id) {
            e.base_speed = val;
            if val <= 0.0 {
                e.distance_remaining = 1e12;
            }
        }
    }

    pub fn recompute_countdown_base_speed(&mut self, owner_id: &str) {
        if owner_id.is_empty() || owner_id == "__LEVEL__" || owner_id == "__LIGHT_TEAM__" {
            return;
        }
        let Some((is_countdown, init_ov)) = self
            .get_entity(owner_id)
            .map(|e| (e.is_countdown, e.initial_override_base_speed))
        else {
            return;
        };
        if !is_countdown {
            return;
        }
        let stacked = self
            .modifier_engine
            .get_modifier_property_sum(owner_id, "BaseSpeed");
        if stacked > 0.0 || init_ov > 0.0 {
            if let Some(e) = self.get_entity_mut(owner_id) {
                e.base_speed = (init_ov + stacked).max(1.0);
            }
        }
    }

    pub fn recompute_entity_damage_res(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let (base_res, is_enemy, base_weak): (FxHashMap<String, f64>, bool, Vec<String>) = {
            let Some(e) = self.get_entity_mut(entity_id) else {
                return;
            };
            if e.base_damage_res.is_none() {
                e.base_damage_res = Some(e.damage_res.clone());
            }
            let bw = e
                .base_weaknesses
                .clone()
                .unwrap_or_else(|| e.weaknesses.clone());
            (e.base_damage_res.clone().unwrap_or_default(), e.is_enemy, bw)
        };
        let default_res_for = |elem: &str| -> f64 {
            if !is_enemy {
                0.0
            } else if base_weak.iter().any(|w| normalize_element(w) == elem) {
                0.0
            } else {
                0.20
            }
        };
        let mut res = base_res;
        let mut mods: Vec<(u64, u64)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed {
                    return None;
                }
                Some((m.spawn_order, uid))
            })
            .collect();
        mods.sort_by_key(|(so, _)| *so);
        for (_, uid) in mods {
            let Some(m) = self.modifier_engine.get_modifier(uid) else {
                continue;
            };
            if let Some(deltas) = m.weak_resistance_deltas.get(entity_id) {
                for (stype, elem, val) in deltas {
                    if stype == "Delta" {
                        let d = default_res_for(elem);
                        *res.entry(elem.clone()).or_insert(d) += *val;
                    } else {
                        res.insert(elem.clone(), *val);
                    }
                }
            }
            if m.owner_id == entity_id {
                for (prop_name, &pval) in &m.properties {
                    if let Some(elem) = super::modifier_engine::element_resistance_delta_prop(prop_name) {
                        let d = default_res_for(elem);
                        *res.entry(elem.to_string()).or_insert(d) += pval;
                    }
                }
            }
        }
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.damage_res = res;
        }
    }

    /// Recompute an entity's `debuff_resist` from its base `debuff_resist` and
    /// all active modifiers' `stacked_status_resistance` declarations.
    pub fn recompute_entity_debuff_resist(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let base_res: FxHashMap<String, f64> = {
            let Some(e) = self.get_entity_mut(entity_id) else {
                return;
            };
            if e.base_debuff_resist.is_none() {
                e.base_debuff_resist = Some(e.debuff_resist.clone());
            }
            e.base_debuff_resist.clone().unwrap_or_default()
        };
        let mut res = base_res;
        let mut mods: Vec<(u64, Vec<(String, f64)>)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed {
                    return None;
                }
                let entries = m.stacked_status_resistance.get(entity_id)?;
                Some((m.spawn_order, entries.clone()))
            })
            .collect();
        mods.sort_by_key(|(so, _)| *so);
        for (_, entries) in mods {
            for (flag, val) in entries {
                if !flag.is_empty() {
                    *res.entry(flag).or_insert(0.0) += val;
                }
            }
        }
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.debuff_resist = res;
        }
    }

    /// Sync an entity's effective `shield` as the max `shield_value` across its active modifiers.
    pub fn sync_entity_shield(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let max_sh = self
            .modifier_engine
            .get_owner_modifier_uids(entity_id, None)
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed { None } else { Some(m.shield_value) }
            })
            .fold(0.0_f64, f64::max);
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.shield = max_sh.max(0.0);
        }
    }

    /// Absorb incoming damage against personal shield (updating active shield modifiers)
    /// and optionally against `__LIGHT_TEAM__` team shield modifiers.
    pub fn absorb_entity_shield(
        &mut self,
        tid: &str,
        raw_dmg: f64,
        allow_team_shield: bool,
    ) -> Result<(f64, f64), String> {
        if raw_dmg <= 0.0 {
            return Ok((0.0, raw_dmg));
        }
        let mut rem = raw_dmg;
        let mut total_absorbed = 0.0;
        let (is_enemy, is_countdown, personal_shield) = match self.get_entity(tid) {
            Some(e) => (e.is_enemy, e.is_countdown, e.shield),
            None => return Ok((0.0, raw_dmg)),
        };
        if personal_shield > 0.0 {
            let absorbed = personal_shield.min(rem);
            if absorbed > 0.0 {
                if let Some(e) = self.get_entity_mut(tid) {
                    e.shield = (e.shield - absorbed).max(0.0);
                }
                rem -= absorbed;
                total_absorbed += absorbed;
                let mut rem_abs = absorbed;
                let mod_uids = self.modifier_engine.get_owner_modifier_uids(tid, None);
                for uid in mod_uids {
                    if rem_abs <= 0.0 {
                        break;
                    }
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        if !m.destroyed && m.shield_value > 0.0 {
                            let used = m.shield_value.min(rem_abs);
                            m.shield_value = (m.shield_value - used).max(0.0);
                            rem_abs -= used;
                        }
                    }
                }
            }
        }
        if allow_team_shield && rem > 0.0 && !is_enemy && !is_countdown {
            let team_uids = self
                .modifier_engine
                .get_owner_modifier_uids("__LIGHT_TEAM__", None);
            for uid in team_uids {
                if rem <= 0.0 {
                    break;
                }
                let Some((destroyed, cur_shd)) = self
                    .modifier_engine
                    .get_modifier(uid)
                    .map(|m| (m.destroyed, m.shield_value))
                else {
                    continue;
                };
                if destroyed || cur_shd <= 0.0 {
                    continue;
                }
                let t_abs = cur_shd.min(rem);
                if t_abs <= 0.0 {
                    continue;
                }
                let new_shd = (cur_shd - t_abs).max(0.0);
                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                    m.shield_value = new_shd;
                }
                total_absorbed += t_abs;
                rem -= t_abs;
                let mut ev_ctx = ExecutionContext::new("", "");
                ev_ctx.param_entity_id = Some("__LIGHT_TEAM__".to_string());
                ev_ctx.change_value = -t_abs;
                self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                if new_shd <= 1e-9 {
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.shield_value = 0.0;
                    }
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
        }
        Ok((total_absorbed, rem))
    }

    pub fn intercept_single_block_damage(
        &mut self,
        target_id: &str,
        raw_dmg: f64,
        allow_overflow: bool,
    ) -> Result<(f64, Option<f64>), String> {
        if raw_dmg <= 0.0 {
            return Ok((raw_dmg, None));
        }
        let uids = self.modifier_engine.get_owner_modifier_uids(target_id, None);
        for uid in uids {
            let cur_opt = self.modifier_engine.get_modifier(uid).and_then(|m| {
                if !m.destroyed
                    && m.behavior_flags.contains("SingleBlock")
                    && m.single_block_cur > 0.0
                {
                    Some(m.single_block_cur)
                } else {
                    None
                }
            });
            let Some(cur_shld) = cur_opt else {
                continue;
            };
            let absorbed = cur_shld.min(raw_dmg);
            let new_shld = (cur_shld - raw_dmg).max(0.0);
            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                m.single_block_cur = new_shld;
                m.dynamic_values.insert(-276442507, new_shld);
            }
            let mut sb_ctx = ExecutionContext::new(target_id, "");
            sb_ctx.param_entity_id = Some(target_id.to_string());
            self.dispatch_event("OnSingleBlockChange", Some(target_id), &mut sb_ctx)?;
            let mut overflow = if allow_overflow {
                (raw_dmg - absorbed).max(0.0)
            } else {
                0.0
            };
            if new_shld <= 0.0 {
                if self.diag_trace_enabled {
                    self.delay_diag.push((
                        self.current_av,
                        target_id.to_string(),
                        cur_shld,
                        overflow,
                        format!("sb_break(cur={cur_shld:.1},raw={raw_dmg:.1},ov={overflow:.1})"),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        Vec::new(),
                    ));
                }
                let mut break_overflow: Option<f64> = None;
                if overflow > 0.0 {
                    if let Some(e) = self.get_entity_mut(target_id) {
                        let cur_hp = e.current_hp;
                        let hp_floor = e.min_locked_hp_floor();
                        if hp_floor > 0.0 && cur_hp >= hp_floor - 1e-6 && cur_hp - overflow < hp_floor {
                            overflow = (cur_hp - hp_floor).max(0.0);
                        }
                        if e.is_enemy && e.monster_phase.max(1) < e.max_phase.max(1) && cur_hp - overflow <= 0.0 {
                            e.vm_limbo_pending = true;
                            overflow = (cur_hp - 1.0).max(0.0);
                        }
                        e.current_hp = (cur_hp - overflow).max(0.0);
                    }
                    break_overflow = Some(overflow);
                }
                self.destroy_modifier_with_lifecycle(uid)?;
                return Ok((0.0, break_overflow));
            }
            return Ok((overflow, None));
        }
        Ok((raw_dmg, None))
    }

    pub fn intercept_team_block_damage(&mut self, target_id: &str, mut raw_dmg: f64) -> Result<f64, String> {
        if raw_dmg <= 0.0 {
            return Ok(raw_dmg);
        }
        let mut uids: Vec<(u64, u64)> = self
            .modifier_engine
            .by_uid
            .iter()
            .filter(|(_, m)| {
                !m.destroyed && m.behavior_flags.contains("TeamBlock") && m.team_block_cur > 0.0
            })
            .map(|(&uid, m)| (m.spawn_order, uid))
            .collect();
        uids.sort_by_key(|&(so, uid)| (so, uid));
        let team_block_hash = dotnet_hash("MDF_TeamBlockValue");
        for (_, uid) in uids {
            let Some((caster_id, ability_name, owner_id, cur, rate, pred)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| {
                    (
                        m.caster_id.clone(),
                        m.ability_name.clone(),
                        m.owner_id.clone(),
                        m.team_block_cur,
                        m.team_block_rate,
                        m.team_block_predicate.clone(),
                    )
                })
            else {
                continue;
            };
            if cur <= 0.0 {
                continue;
            }
            if let Some(ref p_val) = pred {
                let mut p_ctx = ExecutionContext::new(&caster_id, &ability_name);
                p_ctx.modifier_owner_id = Some(owner_id.clone());
                p_ctx.modifier_uid = Some(uid);
                p_ctx.param_entity_id = Some(target_id.to_string());
                if !eval_predicate(self, Some(p_val), &p_ctx)? {
                    continue;
                }
            }
            let eff_rate = rate.clamp(0.0, 1.0);
            let absorbed = cur.min(raw_dmg * eff_rate);
            if absorbed > 0.0 {
                let new_val = (cur - absorbed).max(0.0);
                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                    m.team_block_cur = new_val;
                    m.dynamic_values.insert(team_block_hash, new_val);
                }
                self.modifier_engine.invalidate_stat_cache(&owner_id);
                self.check_dynamic_value_changes(None, Some(uid), team_block_hash, cur, new_val)?;
                raw_dmg -= absorbed;
                let mut cb_ctx = ExecutionContext::new(&caster_id, &ability_name);
                cb_ctx.modifier_owner_id = Some(owner_id.clone());
                cb_ctx.modifier_uid = Some(uid);
                cb_ctx.param_entity_id = Some(target_id.to_string());
                cb_ctx.change_value = -absorbed;
                self.dispatch_event("OnModifierTeamBlockChange", Some(&owner_id), &mut cb_ctx)?;
                if raw_dmg <= 0.0 {
                    break;
                }
            }
        }
        Ok(raw_dmg.max(0.0))
    }

    #[inline(never)]
    fn execute_batch3_task(
        &mut self,
        ttype: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        match ttype {
            "RPG.GameCore.SetResilience" | "RPG.GameCore.WaitParallelTimeStamp" => {}

            "BCOAEFIKBAO" => {
                let rate = self.eval_dynamic_value(map.get("OJGEEODEMMO"), ctx, 1.0).clamp(0.0, 1.0);
                let val = self.eval_dynamic_value(map.get("MCNPMDPMCKM"), ctx, 0.0).max(0.0);
                let pred = map.get("GODIODIIBNC").cloned();
                let tb_hash = dotnet_hash("MDF_TeamBlockValue");
                if let Some(uid) = ctx.modifier_uid {
                    let prev = self
                        .modifier_engine
                        .get_modifier(uid)
                        .map(|m| m.dynamic_values.get(&tb_hash).copied().unwrap_or(m.team_block_cur));
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.team_block_rate = rate;
                        m.team_block_max = val;
                        m.team_block_cur = val;
                        m.team_block_predicate = pred;
                        m.dynamic_values.insert(tb_hash, val);
                    }
                    if let Some(old_v) = prev {
                        self.check_dynamic_value_changes(None, Some(uid), tb_hash, old_v, val)?;
                    }
                }
            }

            "PEMEHFIAHKI" => {
                let mfunc = map.get("HJOALLKGNGP").and_then(Value::as_str).unwrap_or("Set");
                let val = self.eval_dynamic_value(map.get("MIOOGEBNBGL"), ctx, 0.0);
                let tb_hash = dotnet_hash("MDF_TeamBlockValue");
                if let Some(uid) = ctx.modifier_uid {
                    let info = if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        let cur = m.team_block_cur;
                        let old_dv = m.dynamic_values.get(&tb_hash).copied().unwrap_or(cur);
                        let new_val = match mfunc {
                            "Add" => (cur + val).max(0.0),
                            "Sub" | "Minus" => (cur - val).max(0.0),
                            _ => val.max(0.0),
                        };
                        m.team_block_cur = new_val;
                        m.team_block_max = m.team_block_max.max(new_val);
                        m.dynamic_values.insert(tb_hash, new_val);
                        Some((m.owner_id.clone(), old_dv, new_val))
                    } else {
                        None
                    };
                    if let Some((oid, old_dv, new_val)) = info {
                        self.modifier_engine.invalidate_stat_cache(&oid);
                        self.check_dynamic_value_changes(None, Some(uid), tb_hash, old_dv, new_val)?;
                    }
                }
            }

            "RPG.GameCore.SetTargetUniqueName" => {
                self.sync_views();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let uname = map
                    .get("UniqueName")
                    .and_then(|v| {
                        v.as_object()
                            .and_then(|o| o.get("RawString"))
                            .and_then(Value::as_str)
                            .or_else(|| v.as_str())
                    })
                    .unwrap_or("")
                    .to_string();
                if !uname.is_empty() && !targets.is_empty() {
                    self.named_targets_map.insert(uname, targets);
                }
            }

            "RPG.GameCore.ReleaseTargetUniqueName" => {
                let uname = map
                    .get("UniqueName")
                    .and_then(|v| {
                        v.as_object()
                            .and_then(|o| o.get("RawString"))
                            .and_then(Value::as_str)
                            .or_else(|| v.as_str())
                    })
                    .unwrap_or("");
                if !uname.is_empty() {
                    self.named_targets_map.remove(uname);
                }
            }

            "RPG.GameCore.OwnerEntityAddAbility" => {
                self.sync_views();
                let ab_name = str_val(map.get("AbilityName"));
                if !ab_name.is_empty() {
                    let targets = if map.contains_key("TargetType") {
                        resolve_target_type(self, map.get("TargetType"), ctx)
                    } else {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    };
                    let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
                    if let Some(Value::Object(dvs)) = map.get("DynamicValues") {
                        for (dk, dv) in dvs {
                            let val = self.eval_dynamic_num(dv, ctx, 0.0);
                            init_dyn.insert(dotnet_hash(dk), val);
                        }
                    }
                    let on_add: Vec<Value> = self
                        .bundle
                        .abilities
                        .get(&ab_name)
                        .map(|a| a.on_add.clone())
                        .unwrap_or_default();
                    for tid in targets {
                        if tid.is_empty() {
                            continue;
                        }
                        for (&kh, &val) in &init_dyn {
                            self.equip_dynamics
                                .insert((tid.clone(), ab_name.clone(), kh), val);
                            if tid != "__LEVEL__" {
                                self.entity_dynamics.insert((tid.clone(), kh), val);
                            }
                        }
                        if !on_add.is_empty() {
                            let mut sub_ctx = ctx.clone();
                            sub_ctx.caster_id = tid.clone();
                            sub_ctx.ability_name = ab_name.clone();
                            sub_ctx.ability_target_ids = vec![tid.clone()];
                            sub_ctx.modifier_owner_id = Some(tid);
                            sub_ctx.local_dynamics = init_dyn.clone();
                            self.execute_tasks(&on_add, &mut sub_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.AddStageAbilityByName" => {
                self.sync_views();
                let ab_name = str_val(map.get("StageAbilityName"));
                if !ab_name.is_empty() {
                    let owner = "__LEVEL__";
                    let can_replace = map
                        .get("CanReplace")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let has_existing = self
                        .equip_dynamics
                        .keys()
                        .any(|(o, a, _)| o == owner && a == &ab_name);
                    if can_replace || !has_existing {
                        if can_replace {
                            self.equip_dynamics
                                .retain(|(o, a, _), _| !(o == owner && a == &ab_name));
                        }
                        if let Some(Value::Object(dvs)) = map.get("DynamicValues") {
                            for (dk, dv) in dvs {
                                let val = self.eval_dynamic_num(dv, ctx, 0.0);
                                let kh = dotnet_hash(dk);
                                self.equip_dynamics
                                    .insert((owner.to_string(), ab_name.clone(), kh), val);
                            }
                        }
                    }
                    let on_add: Vec<Value> = self
                        .bundle
                        .abilities
                        .get(&ab_name)
                        .map(|a| a.on_add.clone())
                        .unwrap_or_default();
                    if !on_add.is_empty() {
                        let add_key = (owner.to_string(), ab_name.clone());
                        if can_replace || !self.added_abilities.contains(&add_key) {
                            self.added_abilities.insert(add_key);
                            let mut add_ctx = ExecutionContext::new(owner, &ab_name);
                            add_ctx.ability_target_ids = vec![owner.to_string()];
                            self.execute_tasks(&on_add, &mut add_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.StackWeakness" => {
                self.sync_views();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let op_type = map
                    .get("OPType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Override")
                    .to_string();
                let norm_list: Vec<String> = map
                    .get("WeakList")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(normalize_element)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(muid) = ctx.modifier_uid {
                    for tid in targets {
                        if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                            m.stacked_weaknesses
                                .entry(tid.clone())
                                .or_default()
                                .push((op_type.clone(), norm_list.clone()));
                        }
                        self.recompute_entity_weaknesses(&tid, false);
                    }
                } else {
                    for tid in targets {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            match op_type.as_str() {
                                "Override" => e.weaknesses = norm_list.clone(),
                                "Add" | "Attach" => {
                                    for el in &norm_list {
                                        if !e.weaknesses.contains(el) {
                                            e.weaknesses.push(el.clone());
                                        }
                                    }
                                }
                                "Remove" | "Clear" | "ClearAttach" => {
                                    e.weaknesses.retain(|w| !norm_list.contains(w));
                                }
                                "Protected" => {
                                    e.toughness_locked = true;
                                    for el in &norm_list {
                                        e.protected_weaknesses.insert(el.clone());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.ClearWeakness" => {
                self.sync_views();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let raw_op = map.get("OPType").and_then(Value::as_str).unwrap_or("");
                let clear_op = match raw_op {
                    "Protected" => "ClearProtected",
                    "Attach" => "ClearAttach",
                    "Secret" => "ClearSecret",
                    _ => "Clear",
                };
                if clear_op != "ClearSecret" {
                    let norm_list: Vec<String> = map
                        .get("WeakList")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(normalize_element)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                                m.stacked_weaknesses
                                    .entry(tid.clone())
                                    .or_default()
                                    .push((clear_op.to_string(), norm_list.clone()));
                            }
                            self.recompute_entity_weaknesses(&tid, false);
                        }
                    } else {
                        for tid in targets {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                if clear_op == "ClearProtected" {
                                    e.toughness_locked = false;
                                } else {
                                    e.weaknesses.retain(|w| !norm_list.contains(w));
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.StackWeakResistance" => {
                self.sync_views();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let stype = map
                    .get("StackType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Delta")
                    .to_string();
                let mut entries: Vec<(String, String, f64)> = Vec::new();
                if let Some(arr) = map.get("StackResistanceList").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(obj) = item.as_object() {
                            let dt = obj.get("DamageType").and_then(Value::as_str).unwrap_or("");
                            let elem = normalize_element(dt);
                            if !elem.is_empty() {
                                let val = obj
                                    .get("Value")
                                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                                    .unwrap_or(0.0);
                                entries.push((stype.clone(), elem.to_string(), val));
                            }
                        }
                    }
                }
                if !entries.is_empty() {
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                                m.weak_resistance_deltas
                                    .entry(tid.clone())
                                    .or_default()
                                    .extend(entries.clone());
                            }
                            self.recompute_entity_damage_res(&tid);
                        }
                    } else {
                        for tid in targets {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                for (st, elem, val) in &entries {
                                    if st == "Delta" {
                                        let d = if !e.is_enemy {
                                            0.0
                                        } else if e.weaknesses.iter().any(|w| normalize_element(w) == elem) {
                                            0.0
                                        } else {
                                            0.20
                                        };
                                        *e.damage_res.entry(elem.clone()).or_insert(d) += *val;
                                    } else {
                                        e.damage_res.insert(elem.clone(), *val);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.AddWeakByTeamAttackType" => {
                self.sync_views();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let has_res_delta = map.contains_key("ResistanceDeltaValue");
                let res_delta = map
                    .get("ResistanceDeltaValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                let max_count = map
                    .get("AddWeakCountMax")
                    .map(|v| self.eval_dynamic_num(v, ctx, 1.0))
                    .unwrap_or(1.0)
                    .round()
                    .max(1.0) as usize;
                let ret_keys: Vec<String> = map
                    .get("ReturnWeakType")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let prefer_raw = map
                    .get("PreferWeak")
                    .and_then(|v| {
                        v.as_object()
                            .and_then(|o| o.get("DamageType"))
                            .and_then(Value::as_str)
                            .or_else(|| v.as_str())
                    })
                    .unwrap_or("");
                let prefer_elem = normalize_element(prefer_raw);
                let weak_bitmask = |el: &str| -> Option<i32> {
                    match el {
                        "Physical" => Some(1),
                        "Fire" => Some(2),
                        "Ice" => Some(4),
                        "Lightning" | "Thunder" => Some(8),
                        "Wind" => Some(16),
                        "Quantum" => Some(32),
                        "Imaginary" => Some(64),
                        _ => None,
                    }
                };
                let avatars: Vec<(&str, &str, bool)> = self
                    .entities
                    .iter()
                    .filter(|e| {
                        !e.is_enemy
                            && !e.is_countdown
                            && !e.is_battle_event
                            && !e.is_memosprite
                    })
                    .map(|e| (e.name.as_str(), e.element.as_str(), e.current_hp > 0.0))
                    .collect();
                let any_alive = avatars.iter().any(|(_, _, alive)| *alive);
                let mut team_elems: Vec<String> = Vec::new();
                for (_, raw_el, alive) in &avatars {
                    if any_alive && !*alive {
                        continue;
                    }
                    let el = normalize_element(raw_el);
                    if weak_bitmask(el).is_some() && !team_elems.iter().any(|x| x == el) {
                        team_elems.push(el.to_string());
                    }
                }
                let caster_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.clone()
                } else {
                    ctx.modifier_uid
                        .and_then(|u| self.modifier_engine.get_modifier(u))
                        .map(|m| m.caster_id.clone())
                        .unwrap_or_default()
                };
                let on_no_new_weak = map.get("OnNoNewWeak").and_then(Value::as_array).cloned();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                        continue;
                    }
                    if let Some(muid) = ctx.modifier_uid {
                        let had_prev = self.modifier_engine.get_modifier(muid).is_some_and(|m| {
                            m.stacked_weaknesses.contains_key(&tid)
                                || m.weak_resistance_deltas.contains_key(&tid)
                        });
                        if had_prev {
                            if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                                m.stacked_weaknesses.remove(&tid);
                                m.weak_resistance_deltas.remove(&tid);
                            }
                            self.recompute_entity_weaknesses(&tid, false);
                            self.recompute_entity_damage_res(&tid);
                        }
                    }
                    let cur_weak: FxHashSet<String> = self
                        .get_entity(&tid)
                        .map(|e| {
                            e.weaknesses
                                .iter()
                                .map(|w| normalize_element(w).to_string())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut missing: Vec<String> = team_elems
                        .iter()
                        .filter(|el| !cur_weak.contains(el.as_str()))
                        .cloned()
                        .collect();
                    if !prefer_elem.is_empty() {
                        if let Some(pos) = missing.iter().position(|el| el == prefer_elem) {
                            let p = missing.remove(pos);
                            missing.insert(0, p);
                        }
                    }
                    let chosen: Vec<String> = missing.into_iter().take(max_count).collect();
                    if !caster_id.is_empty() && !ret_keys.is_empty() {
                        for (idx, rk) in ret_keys.iter().enumerate() {
                            let val = chosen
                                .get(idx)
                                .and_then(|el| weak_bitmask(el))
                                .unwrap_or(0) as f64;
                            self.entity_dynamics.insert((caster_id.clone(), dotnet_hash(rk)), val);
                        }
                    }
                    if chosen.is_empty() {
                        if let Some(ref tasks) = on_no_new_weak {
                            self.execute_tasks(tasks, ctx)?;
                        }
                        continue;
                    }
                    if let Some(muid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                            for el in &chosen {
                                m.stacked_weaknesses
                                    .entry(tid.clone())
                                    .or_default()
                                    .push(("Attach".to_string(), vec![el.clone()]));
                                if has_res_delta && res_delta.abs() > 1e-12 {
                                    m.weak_resistance_deltas
                                        .entry(tid.clone())
                                        .or_default()
                                        .push(("Delta".to_string(), el.clone(), res_delta));
                                }
                            }
                        }
                        self.recompute_entity_weaknesses(&tid, false);
                        if has_res_delta {
                            self.recompute_entity_damage_res(&tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        for el in &chosen {
                            if !e.weaknesses.contains(el) {
                                e.weaknesses.push(el.clone());
                            }
                            if let Some(bw) = e.base_weaknesses.as_mut() {
                                if !bw.contains(el) {
                                    bw.push(el.clone());
                                }
                            }
                            if has_res_delta && res_delta.abs() > 1e-12 {
                                let d = if e.is_enemy { 0.20 } else { 0.0 };
                                *e.damage_res.entry(el.clone()).or_insert(d) += res_delta;
                                if let Some(bdr) = e.base_damage_res.as_mut() {
                                    *bdr.entry(el.clone()).or_insert(d) += res_delta;
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.StackStatusResistance" => {
                self.sync_views();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let flag = map
                    .get("BehaviorFlag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let val = map
                    .get("Resistance")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                if !flag.is_empty() {
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if tid.is_empty() || tid == "__LEVEL__" {
                                continue;
                            }
                            if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                                m.stacked_status_resistance
                                    .entry(tid.clone())
                                    .or_default()
                                    .push((flag.clone(), val));
                            }
                            self.recompute_entity_debuff_resist(&tid);
                        }
                    } else {
                        for tid in targets {
                            if tid.is_empty() || tid == "__LEVEL__" {
                                continue;
                            }
                            if let Some(e) = self.get_entity_mut(&tid) {
                                *e.debuff_resist.entry(flag.clone()).or_insert(0.0) += val;
                                if let Some(bdr) = e.base_debuff_resist.as_mut() {
                                    *bdr.entry(flag.clone()).or_insert(0.0) += val;
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.RemoveShield" => {
                self.sync_views();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    let fallback = ctx
                        .modifier_owner_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&ctx.caster_id)
                        .to_string();
                    if fallback.is_empty() {
                        vec![]
                    } else {
                        vec![fallback]
                    }
                };
                if let Some(muid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                        m.shield_value = 0.0;
                        m.shield_max = 0.0;
                    }
                }
                for tid in targets {
                    self.sync_entity_shield(&tid);
                }
            }

            "RPG.GameCore.StackShield" => {
                self.sync_views();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let raw_add = map
                    .get("StackValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .max(0.0);
                let raw_cap = map
                    .get("MaxStack")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .max(0.0);
                let caster_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.clone()
                } else {
                    ctx.modifier_uid
                        .and_then(|u| self.modifier_engine.get_modifier(u))
                        .map(|m| m.caster_id.clone())
                        .unwrap_or_default()
                };
                let shield_mult = if !caster_id.is_empty() {
                    (1.0 + self.entity_property(&caster_id, "ShieldAddedRatio")).max(0.0)
                } else {
                    1.0
                };
                let eff_add = raw_add * shield_mult;
                let eff_cap = raw_cap * shield_mult;
                if let Some(muid) = ctx.modifier_uid {
                    let (old_v, new_v) = if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                        let ov = m.shield_value;
                        let nv = if raw_cap > 0.0 {
                            eff_cap.min(ov + eff_add)
                        } else {
                            ov + eff_add
                        };
                        m.shield_value = nv;
                        m.shield_max = m.shield_max.max(nv);
                        (ov, nv)
                    } else {
                        (0.0, 0.0)
                    };
                    let delta = new_v - old_v;
                    for tid in targets {
                        self.sync_entity_shield(&tid);
                        if old_v <= 0.0 && new_v > 0.0 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(if !caster_id.is_empty() { caster_id.clone() } else { tid.clone() });
                            ev_ctx.param_entity2_id = Some(tid);
                            self.dispatch_event("OnListenInitShield", None, &mut ev_ctx)?;
                        } else if delta.abs() > 1e-12 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(tid);
                            ev_ctx.change_value = delta;
                            self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                        }
                    }
                } else {
                    for tid in targets {
                        let Some((old_v, new_v)) = self.get_entity_mut(&tid).map(|e| {
                            let ov = e.shield;
                            let nv = if raw_cap > 0.0 {
                                eff_cap.min(ov + eff_add)
                            } else {
                                ov + eff_add
                            };
                            e.shield = nv;
                            (ov, nv)
                        }) else {
                            continue;
                        };
                        let delta = new_v - old_v;
                        if old_v <= 0.0 && new_v > 0.0 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(if !caster_id.is_empty() { caster_id.clone() } else { tid.clone() });
                            ev_ctx.param_entity2_id = Some(tid);
                            self.dispatch_event("OnListenInitShield", None, &mut ev_ctx)?;
                        } else if delta.abs() > 1e-12 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(tid);
                            ev_ctx.change_value = delta;
                            self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.InitShield" => {
                self.sync_views();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let caster_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.clone()
                } else {
                    ctx.modifier_uid
                        .and_then(|u| self.modifier_engine.get_modifier(u))
                        .map(|m| m.caster_id.clone())
                        .unwrap_or_default()
                };
                let shield_mult = if !caster_id.is_empty() {
                    (1.0 + self.entity_property(&caster_id, "ShieldAddedRatio")).max(0.0)
                } else {
                    1.0
                };
                let val = map
                    .get("ShieldValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .max(0.0)
                    * shield_mult;
                if let Some(muid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut(muid) {
                        m.shield_value = val;
                        m.shield_max = m.shield_max.max(val);
                    }
                }
                for tid in targets {
                    if ctx.modifier_uid.is_some() {
                        self.sync_entity_shield(&tid);
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.shield = e.shield.max(val);
                    }
                    if val > 0.0 {
                        let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                        ev_ctx.param_entity_id = Some(if !ctx.caster_id.is_empty() {
                            ctx.caster_id.clone()
                        } else {
                            tid.clone()
                        });
                        ev_ctx.param_entity2_id = Some(tid);
                        self.dispatch_event("OnListenInitShield", None, &mut ev_ctx)?;
                    }
                }
            }

            "RPG.GameCore.ModifyShield" | "RPG.GameCore.ModifyShieldMax" => {
                self.sync_views();
                let is_max = ttype == "RPG.GameCore.ModifyShieldMax";
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fb = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fb.is_empty() {
                        targets.push(fb);
                    }
                }
                let mod_names: Vec<String> = map
                    .get("ShieldModifiers")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let modify_op = map
                    .get("ModifyOp")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let delta = map
                    .get("FormulaValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                for tid in targets {
                    let matched_uids: Vec<u64> = if !mod_names.is_empty() {
                        self.modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .filter(|&uid| {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| !m.destroyed && mod_names.iter().any(|n| n == &m.name))
                            })
                            .collect()
                    } else if let Some(muid) = ctx.modifier_uid {
                        if self
                            .modifier_engine
                            .get_modifier(muid)
                            .is_some_and(|m| m.owner_id == tid)
                        {
                            vec![muid]
                        } else {
                            vec![]
                        }
                    } else {
                        vec![]
                    };
                    let mut changed_delta = 0.0;
                    for uid in matched_uids {
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                            if is_max {
                                if modify_op == "Set" {
                                    m.shield_max = delta.max(0.0);
                                } else {
                                    m.shield_max = (m.shield_max + delta).max(0.0);
                                }
                            } else {
                                let old_v = m.shield_value;
                                let mut new_v = if modify_op == "Set" {
                                    delta.max(0.0)
                                } else {
                                    (m.shield_value + delta).max(0.0)
                                };
                                if m.shield_max > 0.0 {
                                    new_v = new_v.min(m.shield_max);
                                }
                                m.shield_value = new_v;
                                changed_delta += new_v - old_v;
                            }
                        }
                    }
                    if !is_max {
                        self.sync_entity_shield(&tid);
                        if changed_delta.abs() > 1e-12 {
                            let mut ev_ctx = ExecutionContext::new(&ctx.caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(tid);
                            ev_ctx.change_value = changed_delta;
                            self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.DamageStance" => {
                self.sync_views();
                let tgt_spec = map.get("DefenderTargetType").or_else(|| map.get("TargetType"));
                let mut targets = if tgt_spec.is_some() {
                    resolve_target_type(self, tgt_spec, ctx)
                } else if let Some(pid) = ctx.param_entity_id.as_ref().filter(|s| !s.is_empty()) {
                    vec![pid.clone()]
                } else {
                    vec![]
                };
                if targets.is_empty() {
                    let fb = ctx
                        .param_entity_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| ctx.modifier_owner_id.as_deref().filter(|s| !s.is_empty()))
                        .unwrap_or(&ctx.caster_id)
                        .to_string();
                    if !fb.is_empty() {
                        targets.push(fb);
                    }
                }
                let atk_id = if map.get("AttackerTargetType").is_some() {
                    resolve_target_type(self, map.get("AttackerTargetType"), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| ctx.caster_id.clone())
                } else {
                    ctx.caster_id.clone()
                };
                let force_stance = map
                    .get("ForceStanceDamage")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || map
                        .get("IgnoreMuteBreak")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let explicit_elem = match map.get("StanceDamageType") {
                    Some(Value::Object(sdt)) => {
                        if let Some(dt) = sdt.get("DamageType").and_then(Value::as_str) {
                            normalize_element(dt).to_string()
                        } else if sdt.get("SourceType").and_then(Value::as_str) == Some("ReadTargetType")
                            && sdt.get("ReadTargetType").is_some()
                        {
                            resolve_target_type(self, sdt.get("ReadTargetType"), ctx)
                                .into_iter()
                                .next()
                                .and_then(|rid| self.get_entity(&rid).map(|e| e.element.clone()))
                                .map(|el| normalize_element(&el).to_string())
                                .unwrap_or_default()
                        } else {
                            String::new()
                        }
                    }
                    Some(Value::String(s)) => normalize_element(s).to_string(),
                    _ => String::new(),
                };
                let mut sval = map
                    .get("StanceValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                let ignore_add = map
                    .get("IgnoreAttackerAddRatio")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if sval > 0.0 && !atk_id.is_empty() && self.get_entity(&atk_id).is_some() && !ignore_add {
                    let brk_eff = self.calculate_entity_stat(&atk_id, StatType::BreakEfficiency, false, None);
                    sval *= (1.0 + brk_eff).max(0.0);
                }
                if sval > 0.0 {
                    let has_explicit_elem = !explicit_elem.is_empty();
                    let default_el = if has_explicit_elem {
                        explicit_elem
                    } else {
                        self.get_entity(&atk_id)
                            .map(|e| e.element.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "Fire".to_string())
                    };
                    for tid in targets {
                        let Some((prev_locked, cur_sc)) = self
                            .get_entity(&tid)
                            .map(|e| (e.toughness_locked, e.current_stance_count))
                        else {
                            continue;
                        };
                        let st_el = if !has_explicit_elem && cur_sc > 1 {
                            "Imaginary".to_string()
                        } else {
                            default_el.clone()
                        };
                        if !force_stance && prev_locked {
                            continue;
                        }
                        if force_stance && prev_locked {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.toughness_locked = false;
                            }
                        }
                        let res = self.apply_toughness_reduction(
                            &atk_id,
                            &tid,
                            &st_el,
                            sval,
                            &ctx.ability_name,
                            None,
                        );
                        if force_stance && prev_locked {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.toughness_locked = true;
                            }
                        }
                        res?;
                    }
                }
            }

            _ => {}
        }
        Ok(())
    }

    #[inline(never)]
    fn execute_batch4_task(
        &mut self,
        ttype: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        match ttype {
            "RPG.GameCore.SetDynamicValueByRandom" => {
                self.sync_views();
                if let Some(kh) = map.get("DynamicKey").and_then(parse_hash_from_value) {
                    let lo = self.eval_dynamic_value(map.get("Min"), ctx, 0.0);
                    let hi = self.eval_dynamic_value(map.get("Max"), ctx, lo);
                    let is_int = map.get("IsInt").and_then(Value::as_bool).unwrap_or(false);
                    let val = if is_int {
                        (lo as i64) as f64
                    } else {
                        (lo + hi) * 0.5
                    };
                    self.write_dynamic_scoped(map, ctx, kh, val)?;
                }
            }

            "RPG.GameCore.SetEntityRelationGroup" => {
                self.sync_views();
                let rel = map
                    .get("Relation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("HPShare")
                    .to_string();
                let mains = resolve_target_type(
                    self,
                    map.get("MainTargets").or_else(|| map.get("MainTarget")),
                    ctx,
                );
                let subs = resolve_target_type(
                    self,
                    map.get("SubTargets").or_else(|| map.get("SubTarget")),
                    ctx,
                );
                if let Some(main_id) = mains.first().cloned() {
                    let valid_subs: Vec<String> = subs
                        .into_iter()
                        .filter(|sid| !sid.is_empty() && sid != &main_id)
                        .collect();
                    if rel == "HPShare" {
                        for sid in &valid_subs {
                            self.hp_shared_groups.insert(sid.clone(), main_id.clone());
                        }
                    } else {
                        let grp = self.relation_groups.entry(rel.clone()).or_default();
                        for sid in &valid_subs {
                            grp.insert(sid.clone(), main_id.clone());
                        }
                    }
                    for sid in &valid_subs {
                        let mut s_ctx = ExecutionContext::new(sid.clone(), "");
                        s_ctx.param_entity_id = Some(main_id.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(sid), &mut s_ctx)?;
                    }
                    for sid in &valid_subs {
                        let mut m_ctx = ExecutionContext::new(main_id.clone(), "");
                        m_ctx.param_entity_id = Some(sid.clone());
                        self.dispatch_event(
                            "OnRelationGroupMemberChange",
                            Some(&main_id),
                            &mut m_ctx,
                        )?;
                    }
                    if rel == "HPShare" {
                        self.sync_hp_shared_subtargets(&main_id);
                    }
                }
            }

            "RPG.GameCore.RemoveEntityFromRelationGroup" => {
                self.sync_views();
                let rel = map
                    .get("Relation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("HPShare")
                    .to_string();
                let targets = resolve_target_type(
                    self,
                    map.get("Target")
                        .or_else(|| map.get("TargetType"))
                        .or_else(|| map.get("SubTargets"))
                        .or_else(|| map.get("MainTargets")),
                    ctx,
                );
                if !targets.is_empty() {
                    let mut removed: Vec<(String, String)> = Vec::new();
                    if rel == "HPShare" {
                        self.hp_shared_groups.retain(|sid, mid| {
                            if targets.contains(sid) || targets.contains(mid) {
                                removed.push((sid.clone(), mid.clone()));
                                false
                            } else {
                                true
                            }
                        });
                    } else if let Some(grp) = self.relation_groups.get_mut(&rel) {
                        grp.retain(|sid, mid| {
                            if targets.contains(sid) || targets.contains(mid) {
                                removed.push((sid.clone(), mid.clone()));
                                false
                            } else {
                                true
                            }
                        });
                    }
                    for (sid, mid) in &removed {
                        let mut s_ctx = ExecutionContext::new(sid.clone(), "");
                        s_ctx.param_entity_id = Some(mid.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(sid), &mut s_ctx)?;
                        let mut m_ctx = ExecutionContext::new(mid.clone(), "");
                        m_ctx.param_entity_id = Some(sid.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(mid), &mut m_ctx)?;
                    }
                }
            }

            "RPG.GameCore.TriggerModifierCustomEvent" => {
                self.sync_views();
                let (enum_idx, ev_val) = match map.get("EventType") {
                    Some(Value::Object(em)) => (
                        em.get("EnumIndex").and_then(Value::as_i64).unwrap_or(4) as i32,
                        em.get("Value").and_then(Value::as_i64).unwrap_or(1) as i32,
                    ),
                    _ => (4, 1),
                };
                let dyn_key = map.get("DynamicKey").and_then(parse_hash_from_value);
                let dyn_val = self.eval_dynamic_value(map.get("Value"), ctx, 0.0);
                let include_limbo = map
                    .get("IncludeLimbo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let matches_ev_val = |flags: &FxHashSet<String>| -> bool {
                    if enum_idx != 4 {
                        return true;
                    }
                    match ev_val {
                        1 => flags
                            .iter()
                            .any(|f| f == "STAT_DOT" || f.starts_with("STAT_DOT_")),
                        2 => flags.contains("STAT_DOT_Burn"),
                        3 => flags.contains("STAT_DOT_Electric"),
                        4 => flags.contains("STAT_DOT_Poison"),
                        5 => flags.contains("STAT_DOT_Bleed"),
                        8 => flags.contains("CustomEvent_MonsterChangePhaseTrigger"),
                        13 => flags.contains("1006"),
                        _ => false,
                    }
                };
                for tid in targets {
                    let alive_ok = include_limbo
                        || self
                            .get_entity(&tid)
                            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                    if !alive_ok {
                        continue;
                    }
                    let mut uids: Vec<u64> = self
                        .modifier_engine
                        .get_owner_modifier_uids(&tid, None)
                        .into_iter()
                        .filter(|&uid| {
                            self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                                !m.destroyed
                                    && matches_ev_val(&m.behavior_flags)
                                    && self
                                        .bundle
                                        .lookup_modifier(&m.name, &m.ability_name)
                                        .is_some_and(|d| {
                                            d.callbacks_by_event.contains_key("OnCustomEvent")
                                        })
                            })
                        })
                        .collect();
                    uids.sort_by_key(|&uid| {
                        let is_bs = self
                            .modifier_engine
                            .get_modifier(uid)
                            .and_then(|m| self.bundle.lookup_modifier(&m.name, &m.ability_name))
                            .is_some_and(|d| d.ui_priority == "DealDamageBlackSwan");
                        if is_bs { 1u8 } else { 0u8 }
                    });
                    let mut seen: FxHashSet<u64> = uids.iter().copied().collect();
                    let mut idx = 0usize;
                    while idx < uids.len() {
                        let uid = uids[idx];
                        idx += 1;
                        let still_alive = include_limbo
                            || self
                                .get_entity(&tid)
                                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                        if !still_alive {
                            break;
                        }
                        let Some((m_caster, m_name, m_ab)) = self
                            .modifier_engine
                            .get_modifier(uid)
                            .filter(|m| !m.destroyed)
                            .map(|m| (m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
                        else {
                            continue;
                        };
                        let cb_tasks: Vec<Vec<Value>> = self
                            .bundle
                            .lookup_modifier(&m_name, &m_ab)
                            .and_then(|d| d.callbacks_by_event.get("OnCustomEvent"))
                            .map(|cbs| cbs.iter().map(|c| c.tasks.clone()).collect())
                            .unwrap_or_default();
                        if cb_tasks.is_empty() {
                            continue;
                        }
                        let prev_dyn = if let Some(kh) = dyn_key {
                            self.modifier_engine.get_modifier_mut(uid).map(|m| {
                                let old = m.dynamic_values.insert(kh, dyn_val);
                                (kh, old)
                            })
                        } else {
                            None
                        };
                        for tasks in cb_tasks {
                            let mut sub_ctx = ExecutionContext::new(&m_caster, &m_ab);
                            sub_ctx.modifier_owner_id = Some(tid.clone());
                            sub_ctx.modifier_uid = Some(uid);
                            sub_ctx.param_entity_id = Some(tid.clone());
                            sub_ctx.custom_event_type = (enum_idx, ev_val);
                            self.execute_tasks(&tasks, &mut sub_ctx)?;
                        }
                        if let Some((kh, old)) = prev_dyn {
                            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                                if let Some(ov) = old {
                                    m.dynamic_values.insert(kh, ov);
                                } else {
                                    m.dynamic_values.remove(&kh);
                                }
                            }
                        }
                        let cur_uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                        for new_uid in cur_uids {
                            if seen.contains(&new_uid) {
                                continue;
                            }
                            let ok = self.modifier_engine.get_modifier(new_uid).is_some_and(|m| {
                                !m.destroyed
                                    && m.behavior_flags.contains("DynamicInjectLoop")
                                    && matches_ev_val(&m.behavior_flags)
                                    && self
                                        .bundle
                                        .lookup_modifier(&m.name, &m.ability_name)
                                        .is_some_and(|d| {
                                            d.callbacks_by_event.contains_key("OnCustomEvent")
                                        })
                            });
                            if ok {
                                seen.insert(new_uid);
                                uids.push(new_uid);
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.StackRedStance" => {
                self.sync_views();
                let ratio = self.eval_dynamic_value(map.get("RedStanceRatio"), ctx, 0.0);
                let val = self.eval_dynamic_value(map.get("RedStanceValue"), ctx, 0.0);
                let targets = if let Some(tt) = map.get("TargetType") {
                    let resolved = resolve_target_type(self, Some(tt), ctx);
                    if resolved.is_empty() {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    } else {
                        resolved
                    }
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    let add_rs = if let Some(e) = self.get_entity_mut(&tid) {
                        if e.max_toughness <= 0.0 {
                            0.0
                        } else {
                            let add = (e.max_toughness * ratio + val).max(0.0);
                            if add > 0.0 {
                                e.max_red_stance += add;
                                e.base_red_stance_count += 1;
                                e.red_stance_count += 1;
                                if e.red_stance_active {
                                    e.current_red_stance += add;
                                }
                            }
                            add
                        }
                    } else {
                        0.0
                    };
                    if add_rs > 0.0 {
                        if let Some(uid) = ctx.modifier_uid {
                            if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                                m.stacked_red_stance.0 += add_rs;
                                m.stacked_red_stance.1 += 1;
                            }
                        }
                    }
                }
            }

            "LMJFLOFPDLL" => {
                self.sync_views();
                if let Some(kh) = map
                    .get("FHLJGDGMMHK")
                    .or_else(|| map.get("DynamicKey"))
                    .and_then(parse_hash_from_value)
                {
                    let scope = map
                        .get("AMEKHLANFKP")
                        .or_else(|| map.get("ContextScope"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let val = 1.0f64;
                    if scope == "ContextTaskTemplate" {
                        if let Some(td) = ctx.template_dynamics.as_mut() {
                            td.insert(kh, val);
                        } else {
                            ctx.local_dynamics.insert(kh, val);
                        }
                    } else {
                        let targets = resolve_target_type(
                            self,
                            map.get("OLPAJJAEEHH").or_else(|| map.get("TargetType")),
                            ctx,
                        );
                        if targets.is_empty() {
                            self.write_dynamic_scoped(map, ctx, kh, val)?;
                        } else {
                            for tid in targets {
                                self.write_dynamic_to_target(map, ctx, &tid, kh, val)?;
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.TriggerCustomString" => {
                let cs = str_val(map.get("CustomString"));
                if !cs.is_empty() {
                    self.triggered_custom_strings.push(cs);
                }
            }

            "RPG.GameCore.GlobalModifyInsertAbilityPriority" => {
                let reset = map
                    .get("ResetToDefault")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if reset {
                    self.scheduler.reset_priority_overrides();
                } else if let Some(Value::Object(pm)) = map.get("PriorityKeyMapping") {
                    let mut ov = std::collections::HashMap::new();
                    for (k, v) in pm {
                        if let Some(vs) = v.as_str() {
                            ov.insert(k.clone(), vs.to_string());
                        }
                    }
                    self.scheduler.set_priority_overrides(ov);
                }
            }

            "RPG.GameCore.ModifyEntityBoostPoint" => {
                self.sync_views();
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
                let func = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let val = self.eval_dynamic_value(map.get("ModifyValue"), ctx, 0.0);
                for tid in targets {
                    let cur = self.entity_boost_points.get(&tid).copied().unwrap_or(0.0);
                    let next = match func {
                        "Set" => val,
                        "Sub" => cur - val,
                        _ => cur + val,
                    }
                    .max(0.0);
                    self.entity_boost_points.insert(tid.clone(), next);
                    self.check_property_changes(Some(&tid))?;
                }
            }

            "RPG.GameCore.RemoveModifierByBehaviorFlag" => {
                self.sync_views();
                let mut flags: FxHashSet<String> = FxHashSet::default();
                if let Some(Value::Array(arr)) = map.get("ModifierBehaviorFlags") {
                    for f in arr {
                        if let Some(s) = f.as_str() {
                            if !s.is_empty() {
                                flags.insert(s.to_string());
                            }
                        }
                    }
                }
                if let Some(s) = map.get("BehaviorFlag").and_then(Value::as_str) {
                    if !s.is_empty() {
                        flags.insert(s.to_string());
                    }
                }
                if !flags.is_empty() {
                    let pred = map.get("Predicate");
                    let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                    for tid in targets {
                        let uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                        let mut to_remove: Vec<u64> = Vec::new();
                        for uid in uids {
                            let Some((m_name, m_flags, m_status)) = self
                                .modifier_engine
                                .get_modifier(uid)
                                .filter(|m| {
                                    !m.destroyed
                                        && m.behavior_flags.iter().any(|f| flags.contains(f))
                                })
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
                            if let Some(p) = pred {
                                let mut p_ctx = ctx.clone();
                                p_ctx.param_entity_id = Some(tid.clone());
                                p_ctx.callback_modifier_name = m_name;
                                p_ctx.callback_behavior_flags = m_flags;
                                p_ctx.callback_status_type = m_status;
                                p_ctx.callback_modifier_uid = Some(uid);
                                if !eval_predicate(self, Some(p), &p_ctx).unwrap_or(false) {
                                    continue;
                                }
                            }
                            to_remove.push(uid);
                        }
                        for uid in to_remove {
                            self.destroy_modifier_with_lifecycle(uid)?;
                        }
                    }
                }
            }

            "RPG.GameCore.AttachSkillTypeDisable" => {
                self.sync_views();
                let mut types: Vec<String> = Vec::new();
                for key in ["Types", "ControlSkillTypes"] {
                    if let Some(Value::Array(arr)) = map.get(key) {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                if !s.is_empty() {
                                    types.push(s.to_string());
                                }
                            }
                        }
                    }
                }
                if !types.is_empty() {
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                            for t in &types {
                                m.disabled_skill_types.insert(t.clone());
                            }
                        }
                    } else {
                        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                        for tid in targets {
                            let entry = self.direct_skill_type_disables.entry(tid).or_default();
                            for t in &types {
                                entry.insert(t.clone());
                            }
                        }
                    }
                }
            }

            "DFDELJOIGBJ" | "NKLOMENKLHK" => {
                self.sync_views();
                let key_spec = map
                    .get("FHLJGDGMMHK")
                    .or_else(|| map.get("Key"))
                    .or_else(|| map.get("DynamicKey"));
                let kh_opt = {
                    let formatted =
                        crate::vm::predicates::format_dynamic_raw_string(self, key_spec, ctx);
                    if !formatted.is_empty() {
                        Some(dotnet_hash(&formatted))
                    } else {
                        key_spec.and_then(parse_hash_from_value)
                    }
                };
                if let Some(kh) = kh_opt {
                    let flag = map
                        .get("EKFIEAALOFF")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let val = if flag { 1.0 } else { 0.0 };
                    let targets = resolve_target_type(
                        self,
                        map.get("HILNFHCPEAD").or_else(|| map.get("TargetType")),
                        ctx,
                    );
                    for tid in targets {
                        self.set_entity_dynamic_and_notify(&tid, kh, val)?;
                        if !ctx.ability_name.is_empty() {
                            self.equip_dynamics
                                .insert((tid, ctx.ability_name.clone(), kh), val);
                        }
                    }
                }
            }

            "RPG.GameCore.RandomSelectInTargetList" => {
                // No-op in deterministic parity mode (matches Python _op_noop).
            }

            "RPG.GameCore.ModifySkillPropertyByName" => {
                self.sync_views();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let mut skill_names: Vec<(String, bool)> = Vec::new();
                if let Some(Value::Array(arr)) = map.get("SkillTriggerKeyList") {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            if !s.is_empty() {
                                skill_names.push((s.to_string(), true));
                            }
                        }
                    }
                }
                if skill_names.is_empty() {
                    let sn = str_val(map.get("SkillName"));
                    if !sn.is_empty() {
                        skill_names.push((sn, false));
                    }
                }
                if let Some(Value::Array(props)) = map.get("Properties") {
                    let eval_props: Vec<(String, String, f64)> = props
                        .iter()
                        .filter_map(|p| {
                            let pm = p.as_object()?;
                            let pt = str_val(pm.get("PropertyType"));
                            let op = pm
                                .get("OperatorType")
                                .and_then(Value::as_str)
                                .unwrap_or("Set")
                                .to_string();
                            let v = if op == "Unset" {
                                0.0
                            } else {
                                self.eval_dynamic_value(pm.get("Value"), ctx, 0.0)
                            };
                            Some((pt, op, v))
                        })
                        .collect();
                    for tid in targets {
                        let list = self.skill_property_overrides.entry(tid).or_default();
                        for (sn, persistent) in &skill_names {
                            for (pt, op, v) in &eval_props {
                                if op == "Unset" {
                                    list.retain(|ov| {
                                        !(ov.skill_name == *sn && ov.property_type == *pt)
                                    });
                                } else {
                                    list.push(SkillPropertyOverride {
                                        skill_name: sn.clone(),
                                        property_type: pt.clone(),
                                        operator_type: op.clone(),
                                        value: *v,
                                        persistent: *persistent,
                                    });
                                }
                            }
                        }
                    }
                }
            }

            _ => {}
        }
        Ok(())
    }

    /// Proportionally scale `current_hp` when an entity's `MaxHP` changes due to
    /// modifier add/remove or `StackProperty`/`ModifyProperty` (matches `simulator/status.py`).
    fn sync_entity_hp_after_max_hp_change(
        &mut self,
        entity_id: &str,
        old_max: f64,
        is_removal: bool,
    ) {
        if old_max <= 0.0 || !old_max.is_finite() {
            return;
        }
        let new_max = self.calculate_entity_stat(entity_id, StatType::MaxHpPercent, false, None);
        if !new_max.is_finite() || (new_max - old_max).abs() < 1e-9 {
            return;
        }
        let Some(e) = self.get_entity_mut(entity_id) else {
            return;
        };
        if !is_removal {
            if new_max > old_max && e.current_hp > 0.0 {
                e.current_hp = (e.current_hp * (new_max / old_max)).min(new_max);
            } else if new_max < old_max {
                if !e.is_countdown && e.current_hp > 0.0 {
                    e.current_hp = (e.current_hp * (new_max / old_max)).min(new_max).max(1.0);
                } else {
                    e.current_hp = e.current_hp.min(new_max);
                }
            }
        } else if !e.is_countdown && new_max > 0.0 && new_max < old_max && e.current_hp > 1.0 {
            e.current_hp = (e.current_hp * (new_max / old_max)).min(new_max).max(1.0);
        } else if new_max > 0.0 && e.current_hp > new_max {
            e.current_hp = new_max;
        }
    }

    /// Initialize `OnDynamicValueChange` range states for a newly created modifier
    /// and fire `OnEnterRange` if its current value is already in range.
    fn init_dynamic_value_ranges(&mut self, uid: u64) -> Result<(), String> {
        let Some((owner_id, caster_id, mod_name, ability_name)) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| {
                (
                    m.owner_id.clone(),
                    m.caster_id.clone(),
                    m.name.clone(),
                    m.ability_name.clone(),
                )
            })
        else {
            return Ok(());
        };
        let dvc_list = self
            .bundle
            .lookup_modifier(&mod_name, &ability_name)
            .map(|d| d.on_dynamic_value_change.clone())
            .unwrap_or_default();
        if dvc_list.is_empty() {
            return Ok(());
        }
        for (w_idx, watch) in dvc_list.iter().enumerate() {
            let cur_val = if watch.scope_is_caster {
                self.entity_dynamics
                    .get(&(caster_id.clone(), watch.key_hash))
                    .copied()
                    .unwrap_or(0.0)
            } else {
                self.modifier_engine
                    .get_modifier(uid)
                    .and_then(|m| {
                        m.resolve_bound_value(watch.key_hash)
                            .or_else(|| m.dynamic_values.get(&watch.key_hash).copied())
                    })
                    .or_else(|| {
                        self.entity_dynamics
                            .get(&(owner_id.clone(), watch.key_hash))
                            .copied()
                    })
                    .unwrap_or(0.0)
            };
            for (r_idx, rng) in watch.ranges.iter().enumerate() {
                let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                cb_ctx.modifier_owner_id = Some(owner_id.clone());
                cb_ctx.modifier_uid = Some(uid);
                cb_ctx.param_entity_id = Some(owner_id.clone());
                let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                let in_range = cur_val >= lo - 1e-9 && cur_val <= hi + 1e-9;
                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                    m.range_states
                        .insert(("dvc".to_string(), w_idx, r_idx), in_range);
                }
                if in_range && !rng.on_enter.is_empty() {
                    self.execute_tasks(&rng.on_enter, &mut cb_ctx)?;
                }
            }
        }
        Ok(())
    }

    /// Attach all active `IsHaloStatus` sub-modifiers whose target selector matches
    /// `new_entity_id` (matches `modifier_engine.py:attach_halos_to_new_entity`).
    fn attach_halos_to_new_entity(&mut self, new_entity_id: &str) -> Result<(), String> {
        let mut holders: Vec<(u8, u64, u64, String, String, String, String)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                let bucket = if m.owner_id == "__LEVEL__" { 0 } else { 1 };
                Some((
                    bucket,
                    m.spawn_order,
                    uid,
                    m.owner_id.clone(),
                    m.caster_id.clone(),
                    m.name.clone(),
                    m.ability_name.clone(),
                ))
            })
            .collect();
        holders.sort_by_key(|h| (h.0, h.1));

        for (_, _, parent_uid, owner_id, caster_id, mod_name, ability_name) in holders {
            let halo_subs: Vec<_> = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) => def
                    .sub_modifiers
                    .iter()
                    .filter(|s| s.is_halo)
                    .cloned()
                    .collect(),
                None => continue,
            };
            if halo_subs.is_empty() {
                continue;
            }
            let mut parent_ctx = ExecutionContext::new(&caster_id, &ability_name);
            parent_ctx.modifier_owner_id = Some(owner_id.clone());
            parent_ctx.modifier_uid = Some(parent_uid);
            for sub in halo_subs {
                self.sync_views();
                if let Some(pred) = &sub.predicate {
                    if !eval_predicate(self, Some(pred), &parent_ctx)? {
                        continue;
                    }
                }
                let sub_targets =
                    resolve_target_type(self, sub.target_type.as_ref(), &parent_ctx);
                if !sub_targets.iter().any(|t| t == new_entity_id) {
                    continue;
                }
                let eff_sub_name = if !sub.name.is_empty() {
                    sub.name.as_str()
                } else {
                    sub.reference_mod_name.as_str()
                };
                if self.modifier_engine.has_modifier(
                    new_entity_id,
                    eff_sub_name,
                    Some(&caster_id),
                ) {
                    continue;
                }
                let mut sub_dyn = FxHashMap::default();
                for (dh, spec) in &sub.dynamic_values {
                    let v = spec.eval(|h| self.resolve_hash_value(h, &parent_ctx), 0.0);
                    sub_dyn.insert(*dh, v);
                }
                if let Some(child_uid) = self.add_modifier_with_lifecycle(
                    new_entity_id,
                    &sub.name,
                    &sub.reference_mod_name,
                    None,
                    None,
                    None,
                    false,
                    Some(parent_uid),
                    true,
                    sub_dyn,
                    FxHashMap::default(),
                    &parent_ctx,
                )? {
                    self.modifier_engine.record_sub_modifier_link(
                        parent_uid,
                        new_entity_id.to_string(),
                        sub.name.clone(),
                        child_uid,
                    );
                }
            }
        }
        Ok(())
    }

    fn attach_sub_modifiers(
        &mut self,
        parent_uid: u64,
        mod_name: &str,
        ref_name: &str,
        parent_ctx: &ExecutionContext,
    ) -> Result<(), String> {
        let eff_name = if !mod_name.is_empty() {
            mod_name
        } else {
            ref_name
        };
        let subs = {
            let def_opt = self
                .bundle
                .lookup_modifier(eff_name, &parent_ctx.ability_name)
                .or_else(|| {
                    if !ref_name.is_empty() && ref_name != eff_name {
                        self.bundle
                            .lookup_modifier(ref_name, &parent_ctx.ability_name)
                    } else {
                        None
                    }
                });
            let Some(def) = def_opt else {
                return Ok(());
            };
            if def.sub_modifiers.is_empty() {
                return Ok(());
            }
            def.sub_modifiers.clone()
        };
        for sub in subs {
            self.sync_views();
            if let Some(pred) = &sub.predicate {
                if !eval_predicate(self, Some(pred), parent_ctx)? {
                    continue;
                }
            }
            let sub_targets = resolve_target_type(self, sub.target_type.as_ref(), parent_ctx);
            if sub_targets.is_empty() {
                continue;
            }
            let mut sub_dyn = FxHashMap::default();
            for (dh, spec) in &sub.dynamic_values {
                let v = spec.eval(|h| self.resolve_hash_value(h, parent_ctx), 0.0);
                sub_dyn.insert(*dh, v);
            }
            for stid in sub_targets {
                if let Some(child_uid) = self.add_modifier_with_lifecycle(
                    &stid,
                    &sub.name,
                    &sub.reference_mod_name,
                    None,
                    None,
                    None,
                    false,
                    Some(parent_uid),
                    sub.is_halo,
                    sub_dyn.clone(),
                    FxHashMap::default(),
                    parent_ctx,
                )? {
                    self.modifier_engine.record_sub_modifier_link(
                        parent_uid,
                        stid,
                        sub.name.clone(),
                        child_uid,
                    );
                }
            }
        }
        Ok(())
    }

    pub fn dispatch_event_to_modifiers(
        &mut self,
        uids: &[u64],
        event_name: &str,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        for &uid in uids {
            let Some((owner_id, caster_id, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .filter(|m| !m.destroyed)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            let mut mctx = ctx.clone();
            mctx.caster_id = caster_id;
            mctx.ability_name = ability_name;
            mctx.modifier_owner_id = Some(owner_id);
            mctx.modifier_uid = Some(uid);
            self.dispatch_single_modifier_event(uid, event_name, &mut mctx)?;
        }
        Ok(())
    }

    fn dispatch_single_modifier_event(
        &mut self,
        uid: u64,
        event_name: &str,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let Some((mod_name, ref_name, ability_name)) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| (m.name.clone(), m.reference_mod_name.clone(), m.ability_name.clone()))
        else {
            return Ok(());
        };
        let tasks_list: Vec<Vec<Value>> = {
            let Some(def) = self.bundle.lookup_modifier_with_ref(&mod_name, &ref_name, &ability_name) else {
                return Ok(());
            };
            let Some(cbs) = def.callbacks_by_event.get(event_name) else {
                return Ok(());
            };
            cbs.iter().map(|c| c.tasks.clone()).collect()
        };
        for tasks in tasks_list {
            self.execute_tasks(&tasks, ctx)?;
        }
        Ok(())
    }

    fn exec_damage_by_attack_property(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        if targets.is_empty() {
            return Ok(());
        }
        let atk_prop = map.get("AttackProperty").and_then(Value::as_object);
        let formula_type = atk_prop
            .and_then(|p| p.get("FormulaType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let final_formula = atk_prop
            .and_then(|p| p.get("FinalFormulaType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_elation = formula_type == "ByElationDamage"
            || atk_prop.is_some_and(|p| p.contains_key("ElationDamagePercentage"))
            || atk_prop
                .and_then(|p| p.get("IsElationDamage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let dmg_prop_name = atk_prop
            .and_then(|p| p.get("DamageProperty"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let atk_type = atk_prop
            .and_then(|p| p.get("AttackType"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if ctx.current_attack_type.is_empty() {
                    "Normal".to_string()
                } else {
                    ctx.current_attack_type.clone()
                }
            });
        let is_true_dmg = atk_type == "TrueDamage"
            || atk_prop
                .and_then(|p| p.get("IsTrueDamage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let is_break_dmg = formula_type == "ByBreakDamage";
        let ignore_weakness = atk_prop
            .and_then(|p| p.get("IgnoreWeakness"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_additional_dmg = atk_type == "Pursued" || atk_type == "ElementDamage";
        let is_dot_dmg = atk_type == "DOT";
        let is_indirect = atk_prop
            .and_then(|p| p.get("IsIndirect"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_nonlethal = atk_prop
            .and_then(|p| p.get("IsNonlethal"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let attacker_id = if let Some(ov_spec) = map.get("OverrideAttacker") {
            resolve_target_type(self, Some(ov_spec), ctx)
                .into_iter()
                .next()
                .unwrap_or_else(|| ctx.caster_id.clone())
        } else {
            ctx.caster_id.clone()
        };
        let prop_src_id = if let Some(ov_prop_spec) = map.get("OverrideDamagePropertySource") {
            resolve_target_type(self, Some(ov_prop_spec), ctx)
                .into_iter()
                .next()
                .unwrap_or_else(|| attacker_id.clone())
        } else {
            attacker_id.clone()
        };
        let raw_elem = match atk_prop.and_then(|p| p.get("DamageType")) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(dm)) => {
                if matches!(
                    dm.get("SourceType").and_then(Value::as_str),
                    Some("ReadTargetType" | "ReadTargetTypeNew")
                ) {
                    resolve_target_type(self, dm.get("ReadTargetType"), ctx)
                        .first()
                        .and_then(|tid| self.get_entity(tid))
                        .map(|e| e.element.clone())
                        .unwrap_or_default()
                } else {
                    dm.get("DamageType")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                }
            }
            _ => String::new(),
        };
        let elem = if !raw_elem.is_empty() {
            normalize_element(&raw_elem).to_string()
        } else {
            self.get_entity(&attacker_id)
                .map(|e| normalize_element(&e.element).to_string())
                .unwrap_or_default()
        };

        // Pre-attack lifecycle hooks (matches combat_ops.py::_prepare_attack_hooks)
        // Dispatched ONCE per (attack_seq, attacker_id) BEFORE evaluating HitSplitRatio
        // and reading attacker stats; nested sub-attacks inside OnAfterAttack are skipped.
        let is_equip_sub = ctx.ability_name.starts_with("Ability2") || ctx.ability_name.starts_with("Ability5");
        let is_phase1_pursued =
            atk_type == "Pursued" && self.in_modifier_phase1_depth > 0 && ctx.modifier_uid.is_some();
        let is_modifier_pursued = atk_type == "Pursued" && ctx.modifier_uid.is_some();
        let is_nested_sub = is_true_dmg
            || is_dot_dmg
            || is_modifier_pursued
            || is_break_dmg
            || self.in_after_attack
            || is_equip_sub;
        let is_primary_attack = !is_nested_sub && !is_additional_dmg && !is_indirect;
        let mut prep_ctx = ctx.clone();
        prep_ctx.attack_target_ids = targets.clone();
        prep_ctx.current_attack_type = atk_type.clone();
        let mut first_hit_dmg_boost_offset = 0.0_f64;
        if is_primary_attack {
            let acc_targets = self
                .attack_targets_by_attacker
                .entry(attacker_id.clone())
                .or_default();
            for tid in &targets {
                if !acc_targets.contains(tid) {
                    acc_targets.push(tid.clone());
                }
            }
            let first_hit_in_scope = self.attack_scope_depth == 0
                || self
                    .prepare_attack_fired
                    .insert((self.attack_seq, attacker_id.clone()));
            if first_hit_in_scope {
                self.dispatch_event("OnAttackerPrepareAttackData", Some(&attacker_id), &mut prep_ctx)?;
                self.dispatch_event("OnBeforeAttack", Some(&attacker_id), &mut prep_ctx)?;
                let pre_lba_dmg = self.calculate_entity_stat(&attacker_id, StatType::DmgBoost, false, None);
                let mut lba_ctx = prep_ctx.clone();
                lba_ctx.param_entity_id = Some(attacker_id.clone());
                lba_ctx.param_entity2_id = targets.first().cloned();
                self.dispatch_event("OnListenBeforeAttack", None, &mut lba_ctx)?;
                let post_lba_dmg = self.calculate_entity_stat(&attacker_id, StatType::DmgBoost, false, None);
                let lba_dmg_delta = post_lba_dmg - pre_lba_dmg;
                if lba_dmg_delta.abs() > 1e-12 {
                    first_hit_dmg_boost_offset = -lba_dmg_delta;
                }
            }
        }

        let custom_name = str_val(
            atk_prop
                .and_then(|p| p.get("CustomName"))
                .or_else(|| map.get("CustomName")),
        );
        let damage_tags: Vec<String> = atk_prop
            .and_then(|p| p.get("DamageTag"))
            .or_else(|| map.get("DamageTag"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|tag| match tag {
                        Value::Object(m) => format!(
                            "{}:{}",
                            m.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0),
                            m.get("Value").and_then(Value::as_i64).unwrap_or(0)
                        ),
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut base_ddata: FxHashMap<String, f64> = FxHashMap::default();
        if !is_true_dmg {
            let mut pdd_ctx = prep_ctx.clone();
            let mut pdd_meta: FxHashMap<String, String> = FxHashMap::default();
            pdd_meta.insert("AttackerID".to_string(), attacker_id.clone());
            pdd_meta.insert("Element".to_string(), elem.clone());
            if !custom_name.is_empty() {
                pdd_meta.insert("CustomName".to_string(), custom_name.clone());
            }
            pdd_ctx.damage_data = Some(base_ddata);
            pdd_ctx.damage_meta = Some(pdd_meta);
            pdd_ctx.damage_tags = damage_tags.clone();
            self.dispatch_event("OnAttackerPrepareDamageData", Some(&attacker_id), &mut pdd_ctx)?;
            base_ddata = pdd_ctx.damage_data.unwrap_or_default();
        }

        let mut hit_split = self.eval_dynamic_value(
            atk_prop.and_then(|p| p.get("HitSplitRatio")),
            ctx,
            1.0,
        );
        let equal_split = map
            .get("EqualSplitInTargets")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if equal_split {
            let real_cnt = targets
                .iter()
                .filter(|tid| {
                    tid.as_str() != "__LEVEL__"
                        && self.get_entity(tid).is_some_and(|e| {
                            e.current_hp > 0.0 || e.is_infinite_hp || e.in_deathrattle_limbo
                        })
                })
                .count();
            if real_cnt > 1 {
                hit_split /= real_cnt as f64;
            }
        }
        let raw_pct = if is_break_dmg && atk_prop.is_some_and(|p| p.contains_key("BreakDamagePercentage")) {
            self.eval_dynamic_value(atk_prop.and_then(|p| p.get("BreakDamagePercentage")), ctx, 0.0)
        } else if is_elation && atk_prop.is_some_and(|p| p.contains_key("ElationDamagePercentage")) {
            self.eval_dynamic_value(atk_prop.and_then(|p| p.get("ElationDamagePercentage")), ctx, 0.0)
        } else {
            self.eval_dynamic_value(
                atk_prop
                    .and_then(|p| p.get("DamagePercentage"))
                    .or_else(|| map.get("DamagePercentage")),
                ctx,
                0.0,
            )
        };
        let raw_val = self.eval_dynamic_value(
            atk_prop
                .and_then(|p| p.get("DamageValue"))
                .or_else(|| map.get("DamageValue")),
            ctx,
            0.0,
        );
        let extra_formula_type = atk_prop
            .and_then(|p| p.get("ExtraFormulaType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let extra_pct = if !extra_formula_type.is_empty()
            && atk_prop.is_some_and(|p| p.contains_key("ExtraDamagePercentage"))
        {
            self.eval_dynamic_value(
                atk_prop.and_then(|p| p.get("ExtraDamagePercentage")),
                ctx,
                0.0,
            )
        } else {
            0.0
        };
        let stance_spec = atk_prop
            .and_then(|p| p.get("StanceValue"))
            .or_else(|| map.get("StanceValue"));
        let mut raw_stance = self.eval_dynamic_value(stance_spec, ctx, 0.0);
        if raw_stance <= 0.0 && stance_spec.is_some_and(|v| !v.is_null()) {
            let ab_l = &ctx.ability_name;
            if ab_l.contains("Skill01") || atk_type == "Normal" || atk_type == "Servant" {
                raw_stance = 30.0;
            } else if ab_l.contains("Skill03")
                || atk_type == "Ultra"
                || ab_l.contains("Skill02")
                || atk_type == "BPSkill"
            {
                raw_stance = 60.0;
            } else if atk_type == "Insert" || atk_type == "Pursued" {
                raw_stance = 15.0;
            }
        }
        let stance_val = raw_stance * hit_split;
        let sp_hit_ratio = self.eval_dynamic_value(
            atk_prop
                .and_then(|p| p.get("SPHitRatio"))
                .or_else(|| map.get("SPHitRatio")),
            ctx,
            0.0,
        );

        let attacker_is_enemy = self.get_entity(&attacker_id).is_some_and(|e| e.is_enemy);
        let is_enemy_to_player_base_dmg = final_formula == "ByBaseDamage"
            && raw_pct == 0.0
            && attacker_is_enemy
            && !targets.is_empty()
            && targets
                .iter()
                .all(|t| self.get_entity(t).is_some_and(|e| !e.is_enemy));
        let is_level_base_dmg =
            final_formula == "ByBaseDamage" && attacker_id == "__LEVEL__" && is_true_dmg;
        let is_enemy_self_base_dmg = final_formula == "ByBaseDamage"
            && attacker_is_enemy
            && !targets.is_empty()
            && targets
                .iter()
                .all(|t| self.get_entity(t).is_some_and(|e| e.is_enemy));
        let by_base_fastpath =
            is_enemy_to_player_base_dmg || is_level_base_dmg || is_enemy_self_base_dmg;
        if by_base_fastpath {
            let src_max_hp = if is_enemy_self_base_dmg
                && formula_type == "ByMaxHP"
                && self.get_entity(&attacker_id).is_some()
            {
                Some(self.calculate_entity_stat(&attacker_id, StatType::MaxHpPercent, false, None))
            } else {
                None
            };
            let attacker_removed = ctx.modifier_uid.is_none()
                && self.get_entity(&attacker_id).is_some_and(|e| e.removed_from_battle);
            let mut total_captured = 0.0;
            for tid in &targets {
                if attacker_removed {
                    continue;
                }
                let (target_was_alive, tgt_is_enemy) = self
                    .get_entity(tid)
                    .map(|e| ((e.current_hp > 0.0 || e.is_infinite_hp) && !e.removed_from_battle, e.is_enemy))
                    .unwrap_or((false, false));
                if !target_was_alive {
                    continue;
                }
                let raw_dmg = if (is_level_base_dmg || is_enemy_self_base_dmg)
                    && formula_type == "ByMaxHP"
                {
                    let base_hp = src_max_hp.unwrap_or_else(|| {
                        self.calculate_entity_stat(tid, StatType::MaxHpPercent, false, None)
                    });
                    (base_hp * (raw_pct * hit_split) + raw_val * hit_split).max(0.0)
                } else {
                    (raw_val * hit_split).max(0.0)
                };
                let mut actual_hp_loss = 0.0;
                let mut neg_hp_event_dmg = 0.0;
                let mut became_dead = false;
                let mut lock_hp_reached = false;
                let is_inf = self
                    .get_entity(tid)
                    .map(|e| e.is_infinite_hp || e.vm_phase_change_pending)
                    .unwrap_or(true);
                let mut shd_absorbed = 0.0;
                let mut rem = if !is_inf && raw_dmg > 0.0 {
                    if !is_true_dmg {
                        let (abs, after_shd) = self.absorb_entity_shield(tid, raw_dmg, true)?;
                        shd_absorbed = abs;
                        if after_shd > 0.0 {
                            self.intercept_team_block_damage(tid, after_shd)?
                        } else {
                            0.0
                        }
                    } else {
                        raw_dmg
                    }
                } else {
                    0.0
                };
                let shared_main_alive = self
                    .hp_shared_groups
                    .get(tid)
                    .filter(|mid| mid.as_str() != tid.as_str())
                    .is_some_and(|mid| self.get_entity(mid).is_some_and(|m| m.current_hp > 0.0));
                let mut should_fire_mortal = false;
                let mut phase_floor: f64 = 0.0;
                let mut limbo_triggered = false;
                let mut can_apply_dmg = false;
                if shared_main_alive && !is_inf && rem > 0.0 {
                    actual_hp_loss = self.propagate_hp_shared_group_with_floor(
                        tid,
                        rem,
                        &attacker_id,
                        is_nonlethal,
                    )?;
                } else {
                    if let Some(te) = self.get_entity_mut(tid) {
                        if !te.is_infinite_hp && !te.vm_phase_change_pending && raw_dmg > 0.0 {
                            can_apply_dmg = true;
                            let hp_floor = te.min_locked_hp_floor();
                            let before_hp = te.current_hp;
                            if is_nonlethal {
                                let nonlethal_floor = before_hp.min(1.0);
                                phase_floor = phase_floor.max(nonlethal_floor);
                                rem = rem.min((before_hp - nonlethal_floor).max(0.0));
                            }
                            if hp_floor > 0.0
                                && before_hp >= hp_floor - 1e-6
                                && before_hp - rem < hp_floor - 1e-6
                            {
                                lock_hp_reached = true;
                                rem = (before_hp - hp_floor).max(0.0);
                            }
                            if !is_nonlethal && te.is_enemy && rem > 0.0 && before_hp > 0.0 && before_hp - rem <= 0.0 {
                                if te.monster_phase.max(1) < te.max_phase.max(1) {
                                    phase_floor = 1.0;
                                    te.vm_limbo_pending = true;
                                    limbo_triggered = true;
                                } else {
                                    should_fire_mortal = true;
                                }
                            }
                        }
                    }
                    if should_fire_mortal {
                        let mut mortal_ctx = ExecutionContext::new(tid, "");
                        mortal_ctx.param_entity_id = Some(tid.clone());
                        mortal_ctx.change_value = rem;
                        mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                        self.dispatch_event("OnBeforeMortallyWonded", Some(tid), &mut mortal_ctx)?;
                    }
                    if can_apply_dmg {
                        if let Some(te) = self.get_entity_mut(tid) {
                            let hp_floor = te.min_locked_hp_floor().max(phase_floor);
                            let before_hp = te.current_hp;
                            if !te.is_enemy
                                && te.negative_hp_enabled
                                && rem > 0.0
                                && before_hp > 0.0
                                && before_hp - rem < before_hp.min(1.0)
                            {
                                let neg_floor = before_hp.min(1.0).max(hp_floor);
                                te.current_hp = neg_floor;
                                actual_hp_loss = (before_hp - neg_floor).max(0.0);
                                let overflow = (rem - actual_hp_loss).max(0.0);
                                if overflow > 0.0 {
                                    te.negative_hp += overflow;
                                }
                                if actual_hp_loss == 0.0 {
                                    neg_hp_event_dmg = rem;
                                }
                            } else {
                                te.current_hp = (te.current_hp - rem).max(hp_floor);
                                actual_hp_loss = (before_hp - te.current_hp).max(0.0);
                                if before_hp > 0.0 && te.current_hp <= 0.0 {
                                    became_dead = true;
                                }
                            }
                        }
                    }
                    if lock_hp_reached {
                        let mut lock_ctx = ExecutionContext::new(tid, "");
                        lock_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnLockHPThresholdReached", Some(tid), &mut lock_ctx)?;
                    }
                    if actual_hp_loss > 0.0 {
                        self.sync_hp_shared_subtargets(tid);
                    }
                }
                if became_dead {
                    if self
                        .modifier_engine
                        .has_behavior_flag(tid, "Deathrattle", None)
                    {
                        if let Some(te) = self.get_entity_mut(tid) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
                        self.pending_dying_entities
                            .push((tid.clone(), attacker_id.clone()));
                    }
                }
                if actual_hp_loss > 0.0 {
                    self.emit_hp_change(
                        tid,
                        -actual_hp_loss,
                        Some(&attacker_id),
                        &atk_type,
                        true,
                    )?;
                } else if neg_hp_event_dmg > 0.0 {
                    self.emit_hp_change(
                        tid,
                        -neg_hp_event_dmg,
                        Some(&attacker_id),
                        &atk_type,
                        true,
                    )?;
                }
                if limbo_triggered {
                    self.trigger_or_defer_limbo(tid, &attacker_id)?;
                }
                if attacker_is_enemy
                    && !tgt_is_enemy
                    && !is_true_dmg
                    && !is_dot_dmg
                    && target_was_alive
                    && sp_hit_ratio > 0.0
                {
                    let sp_base = self.resolve_enemy_sp_hit_base(&attacker_id, &ctx.ability_name);
                    let sp_hit = sp_base * sp_hit_ratio * hit_split;
                    if sp_hit > 0.0 {
                        let energy_tid = self
                            .get_entity(tid)
                            .and_then(|e| {
                                if e.is_memosprite {
                                    e.master_name.clone()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_else(|| tid.clone());
                        let can_gain = self
                            .get_entity(&energy_tid)
                            .is_some_and(|e| !e.uses_special_sp);
                        if can_gain {
                            let tgt_err = self.calculate_entity_stat(&energy_tid, StatType::Err, false, None);
                            if let Some(te) = self.get_entity_mut(&energy_tid) {
                                te.energy = (te.energy + sp_hit * tgt_err).clamp(0.0, te.max_energy);
                            }
                        }
                    }
                }
                let cap_dmg = if self.get_entity(tid).is_some_and(|e| e.barrier_guarded) {
                    0.0
                } else {
                    (raw_dmg - shd_absorbed).max(0.0)
                };
                total_captured += cap_dmg;
                if is_enemy_to_player_base_dmg {
                    if raw_dmg > 0.0 {
                        let bd = DamageBreakdown {
                            base_dmg: raw_dmg,
                            crit_mult: 1.0,
                            is_crit: false,
                            dmg_boost_mult: 1.0,
                            def_mult: 1.0,
                            res_mult: 1.0,
                            vuln_mult: 1.0,
                            reduction_mult: 1.0,
                            barrier_mult: 1.0,
                            fatigue_mult: 1.0,
                            final_damage: raw_dmg,
                            dmg_boost: 0.0,
                            def_shred: 0.0,
                            eff_res: 0.0,
                            elation_point_num: 0.0,
                            punchline_mult: 1.0,
                        };
                        self.damage_log.push(DamageEventRecord {
                            av: self.current_av,
                            attacker_id: attacker_id.clone(),
                            target_id: tid.clone(),
                            ability_name: ctx.ability_name.clone(),
                            element: elem.clone(),
                            skill_type: ctx.current_skill_type.clone(),
                            attack_type: atk_type.clone(),
                            toughness_damage: 0.0,
                            is_dot: false,
                            breakdown: bd,
                        });
                    }
                    let mut abha_ctx = ctx.clone_with_param(Some(attacker_id.clone()));
                    abha_ctx.attack_target_ids = targets.clone();
                    abha_ctx.current_attack_type = atk_type.clone();
                    let mut dmap = base_ddata.clone();
                    dmap.insert("FinalDamage".to_string(), raw_dmg);
                    dmap.insert("Result_FinalDamageBase".to_string(), raw_dmg);
                    abha_ctx.damage_data = Some(dmap);
                    self.dispatch_event("OnAfterBeingHitAll", Some(tid), &mut abha_ctx)?;
                    let mut labha_ctx = abha_ctx;
                    labha_ctx.param_entity_id = Some(tid.clone());
                    labha_ctx.param_entity2_id = Some(attacker_id.clone());
                    self.dispatch_event("OnListenAfterBeingHitAll", None, &mut labha_ctx)?;
                }
            }
            if is_enemy_to_player_base_dmg && !is_true_dmg {
                let mut laha_ctx = prep_ctx;
                let mut final_dd = base_ddata;
                final_dd.insert("FinalDamage".to_string(), total_captured);
                final_dd.insert("Result_FinalDamageBase".to_string(), total_captured);
                laha_ctx.damage_data = Some(final_dd);
                laha_ctx.param_entity_id = Some(attacker_id.clone());
                self.dispatch_event("OnListenAfterHitAll", None, &mut laha_ctx)?;
            } else if is_enemy_self_base_dmg
                && ctx.modifier_uid.is_none()
                && atk_type != "Pursued"
                && is_primary_attack
            {
                let eff_sk_type = if ctx.current_skill_type.is_empty() {
                    atk_type.clone()
                } else {
                    ctx.current_skill_type.clone()
                };
                let merged_targets = self
                    .attack_targets_by_attacker
                    .get(&attacker_id)
                    .cloned()
                    .unwrap_or_else(|| targets.clone());
                let same_attacker = self
                    .pending_after_attack
                    .as_ref()
                    .is_some_and(|p| p.attacker_id == attacker_id);
                if same_attacker {
                    if let Some(p) = self.pending_after_attack.as_mut() {
                        p.total_damage += total_captured;
                        for tid in merged_targets {
                            if !p.target_ids.contains(&tid) {
                                p.target_ids.push(tid);
                            }
                        }
                    }
                } else {
                    if self.pending_after_attack.is_some() {
                        self.settle_attack_boundary()?;
                    }
                    self.pending_after_attack = Some(PendingAfterAttack {
                        attacker_id: attacker_id.clone(),
                        ability_name: ctx.ability_name.clone(),
                        target_ids: merged_targets,
                        attack_type: atk_type,
                        skill_type: eff_sk_type,
                        total_damage: total_captured,
                        base_ddata,
                    });
                }
                if self.attack_scope_depth == 0 {
                    self.settle_attack_boundary()?;
                }
            }
            return Ok(());
        }

        let elem_pen_key = element_penetrate_prop(&elem).map(|p| format!("Attacker_{p}"));
        let mut total_captured = 0.0;
        let mut any_alive_target_hit = false;
        let mut last_attacker_is_enemy = attacker_is_enemy;
        let mut deferred_splits: Vec<(Vec<String>, f64, DamageInput)> = Vec::new();

        for (t_idx, tid) in targets.iter().enumerate() {
            let Some((tgt_level, tgt_is_enemy, tgt_is_broken, tgt_tdr, tgt_barrier, has_weak, target_was_alive, tgt_dr_bypass, tgt_vm_limbo_pending)) =
                self.get_entity(tid).map(|e| {
                    let hw = !elem.is_empty()
                        && e.weaknesses.iter().any(|w| normalize_element(w) == elem);
                    (
                        e.level,
                        e.is_enemy,
                        e.is_broken,
                        e.toughness_dmg_reduction,
                        e.barrier_guarded,
                        hw,
                        e.current_hp > 0.0 || e.is_infinite_hp,
                        e.in_deathrattle_limbo && e.deathrattle_stripped && !self.in_after_attack,
                        e.vm_limbo_pending,
                    )
                })
            else {
                continue;
            };
            if is_break_dmg && (!target_was_alive || tgt_vm_limbo_pending) {
                continue;
            }
            if target_was_alive {
                any_alive_target_hit = true;
            }

            let mut ddata = base_ddata.clone();
            ddata.insert("DamagePercentage".to_string(), raw_pct * hit_split);
            ddata.insert("DamageValue".to_string(), raw_val * hit_split);
            ddata.insert("AttackData_RawDamagePercentage".to_string(), raw_pct);
            ddata.insert("AttackData_RawDamageValue".to_string(), raw_val);
            ddata.insert(
                "IsConvertDamage".to_string(),
                if is_true_dmg { 1.0 } else { 0.0 },
            );

            let mut dmeta: FxHashMap<String, String> = FxHashMap::default();
            dmeta.insert("AttackerID".to_string(), attacker_id.clone());
            dmeta.insert("Element".to_string(), elem.clone());
            if !custom_name.is_empty() {
                dmeta.insert("CustomName".to_string(), custom_name.clone());
            }

            let mut hit_ctx = ctx.clone_with_param(Some(tid.clone()));
            hit_ctx.attack_target_ids = targets.clone();
            hit_ctx.current_attack_type = if is_break_dmg && is_dot_dmg {
                "Dot".to_string()
            } else {
                atk_type.clone()
            };
            hit_ctx.damage_data = Some(ddata);
            hit_ctx.damage_meta = Some(dmeta);
            hit_ctx.damage_tags = damage_tags.clone();

            // Pre-hit callbacks so modifiers can inject damage bonuses via ModifyDamageData / HitDamageSplit
            let bh_lo = self.modifier_engine.next_order_snapshot();
            let prev_hit_cutoff = self.modifier_engine.active_hit_order_cutoff;
            self.hit_damage_split_stack.push((1.0, Vec::new()));
            let mut apc_deferred_this_hit = false;
            let pre_hit_res = (|| -> Result<(), String> {
                let caster_is_non_enemy = self
                    .get_entity(&ctx.caster_id)
                    .map(|e| !e.is_enemy)
                    .unwrap_or(false);
                if caster_is_non_enemy
                    && !is_nested_sub
                    && !is_additional_dmg
                    && !is_indirect
                    && !is_true_dmg
                    && !is_dot_dmg
                {
                    let bba_key = (self.attack_seq, attacker_id.clone(), tid.clone());
                    if self.before_being_attacked_fired.insert(bba_key) {
                        let mut bba_ctx = hit_ctx.clone();
                        bba_ctx.param_entity_id = Some(attacker_id.clone());
                        self.dispatch_event("OnBeforeBeingAttacked", Some(tid), &mut bba_ctx)?;
                        if bba_ctx.damage_data.is_some() {
                            hit_ctx.damage_data = bba_ctx.damage_data;
                        }
                    }
                }
                if !is_true_dmg {
                    self.dispatch_event("OnBeforeHitAll", Some(&attacker_id), &mut hit_ctx)?;
                    let mut lbha_ctx = hit_ctx.clone();
                    lbha_ctx.param_entity_id = Some(attacker_id.clone());
                    lbha_ctx.param_entity2_id = Some(tid.clone());
                    self.dispatch_event("OnListenBeforeHitAll", None, &mut lbha_ctx)?;
                    if lbha_ctx.damage_data.is_some() {
                        hit_ctx.damage_data = lbha_ctx.damage_data;
                    }
                    let mut bbha_ctx = hit_ctx.clone();
                    bbha_ctx.param_entity_id = Some(attacker_id.clone());
                    self.dispatch_event("OnBeforeBeingHitAll", Some(tid), &mut bbha_ctx)?;
                    if bbha_ctx.damage_data.is_some() {
                        hit_ctx.damage_data = bbha_ctx.damage_data;
                    }
                }
                self.apc_defer_depth += 1;
                apc_deferred_this_hit = true;
                self.modifier_engine.active_hit_order_cutoff =
                    Some(self.modifier_engine.next_order_snapshot());
                if !is_true_dmg && !is_nested_sub {
                    self.dispatch_event("OnBeforeHit", Some(&attacker_id), &mut hit_ctx)?;
                    let mut lbh_ctx = hit_ctx.clone();
                    lbh_ctx.param_entity_id = Some(attacker_id.clone());
                    lbh_ctx.param_entity2_id = Some(tid.clone());
                    self.dispatch_event("OnListenBeforeHit", None, &mut lbh_ctx)?;
                    if lbh_ctx.damage_data.is_some() {
                        hit_ctx.damage_data = lbh_ctx.damage_data;
                    }
                    if !is_additional_dmg && !is_indirect {
                        let mut bbh_ctx = hit_ctx.clone();
                        bbh_ctx.param_entity_id = Some(attacker_id.clone());
                        self.dispatch_event("OnBeforeBeingHit", Some(tid), &mut bbh_ctx)?;
                        if bbh_ctx.damage_data.is_some() {
                            hit_ctx.damage_data = bbh_ctx.damage_data;
                        }
                        let mut lbbh_ctx = hit_ctx.clone();
                        lbbh_ctx.param_entity_id = Some(tid.clone());
                        lbbh_ctx.param_entity2_id = Some(attacker_id.clone());
                        self.dispatch_event("OnListenBeforeBeingHit", None, &mut lbbh_ctx)?;
                        if lbbh_ctx.damage_data.is_some() {
                            hit_ctx.damage_data = lbbh_ctx.damage_data;
                        }
                    }
                }
                Ok(())
            })();
            let (split_self_ratio, split_entries) = self
                .hit_damage_split_stack
                .pop()
                .unwrap_or((1.0, Vec::new()));
            if let Err(err) = pre_hit_res {
                if apc_deferred_this_hit {
                    self.modifier_engine.active_hit_order_cutoff = prev_hit_cutoff;
                    self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                }
                return Err(err);
            }
            let bh_hi = self.modifier_engine.next_order_snapshot();
            let bh_span = if bh_hi > bh_lo { Some((bh_lo, bh_hi)) } else { None };

            // Mirror Python SimCombatPort.attack: skip damage & toughness when attacker (without modifier snapshot) or target was removed from battle (e.g. ForceKill)
            let attacker_removed = ctx.modifier_uid.is_none()
                && self.get_entity(&attacker_id).is_some_and(|e| e.removed_from_battle);
            let target_removed = self.get_entity(tid).is_some_and(|e| e.removed_from_battle);
            if attacker_removed || target_removed {
                if apc_deferred_this_hit {
                    self.modifier_engine.active_hit_order_cutoff = prev_hit_cutoff;
                    self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                    if self.apc_defer_depth == 0 {
                        self.flush_dirty_apc()?;
                    }
                }
                continue;
            }

            // Recompute live attacker & target stats AFTER pre-attack and pre-hit callbacks
            let live_prop_ent = self.get_entity(&prop_src_id);
            let caster_snap = if live_prop_ent.is_none() {
                ctx.modifier_uid
                    .and_then(|u| self.modifier_engine.get_modifier(u))
                    .and_then(|m| m.caster_snapshot.clone())
            } else {
                None
            };
            let (attacker_level, attacker_is_enemy, elem_dmg_boost) = if let Some(e) = live_prop_ent
            {
                let edb = if elem.is_empty()
                    || e.element.is_empty()
                    || normalize_element(&e.element) == elem
                {
                    e.base_elem_dmg_boost
                } else {
                    0.0
                };
                (e.level, e.is_enemy, edb)
            } else if let Some(snap) = caster_snap.as_ref() {
                let edb = if elem.is_empty()
                    || snap.element.is_empty()
                    || normalize_element(&snap.element) == elem
                {
                    snap.base_elem_dmg_boost
                } else {
                    0.0
                };
                (snap.level, snap.is_enemy, edb)
            } else {
                (80, false, 0.0)
            };
            let base_stat = if is_elation {
                crate::damage::elation_basic_level_damage(attacker_level)
            } else if let Some(snap) = caster_snap.as_ref() {
                if formula_type == "ByMaxHP" || dmg_prop_name == "MaxHP" || formula_type == "BySummonerMaxHP" {
                    snap.max_hp
                } else if formula_type == "ByDefence" || dmg_prop_name == "Defence" {
                    snap.def
                } else {
                    snap.atk
                }
            } else if formula_type == "ByMaxHP" || dmg_prop_name == "MaxHP" {
                self.calculate_entity_stat(&prop_src_id, StatType::MaxHpPercent, false, None)
            } else if formula_type == "BySummonerMaxHP" {
                let sum_id = self
                    .get_entity(&prop_src_id)
                    .and_then(|e| e.master_name.clone())
                    .unwrap_or_else(|| prop_src_id.clone());
                self.calculate_entity_stat(&sum_id, StatType::MaxHpPercent, false, None)
            } else if formula_type == "ByDefence" || dmg_prop_name == "Defence" {
                self.calculate_entity_stat(&prop_src_id, StatType::Def, false, None)
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::AtkBase, false, None)
            };
            let base_crit_rate = if let Some(snap) = caster_snap.as_ref() {
                snap.crit_rate
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::CritRate, false, None)
            };
            let base_crit_dmg = if let Some(snap) = caster_snap.as_ref() {
                snap.crit_dmg
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::CritDmg, false, None)
            };
            let base_dmg_boost = (if let Some(snap) = caster_snap.as_ref() {
                snap.dmg_boost
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::DmgBoost, false, None)
            }) + elem_dmg_boost
                + if t_idx == 0 && first_hit_dmg_boost_offset.abs() > 1e-12 {
                    first_hit_dmg_boost_offset
                } else {
                    0.0
                };
            let base_res_pen = if let Some(snap) = caster_snap.as_ref() {
                snap.res_pen
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::ResPen, false, None)
                    + self.modifier_engine.get_element_res_pen(&prop_src_id, &elem)
            };
            let base_def_ignore = if let Some(snap) = caster_snap.as_ref() {
                snap.def_ignore
            } else {
                self.calculate_entity_stat(
                    &prop_src_id,
                    StatType::DefShred,
                    false,
                    Some(StatusCategory::Buff),
                )
            };
            let base_elation = if let Some(snap) = caster_snap.as_ref() {
                snap.elation
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::Elation, false, None)
            };
            let base_elation_extra = if let Some(snap) = caster_snap.as_ref() {
                snap.elation_extra
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::ElationExtra, false, None)
            };
            let perm_base_mult = self.modifier_engine.get_base_damage_multi_ratio(&attacker_id);

            let dd = hit_ctx.damage_data.as_ref().unwrap();
            let dget = |k: &str| dd.get(k).copied().unwrap_or(0.0);
            let base_mult_ratio = dget("Attacker_BaseDamageMultiRatio");
            let (eff_mult, eff_flat) = if is_break_dmg {
                let base_break = crate::damage::avatar_break_base_damage(attacker_level);
                let mut be = if let Some(snap) = caster_snap.as_ref() {
                    snap.break_effect
                } else {
                    self.calculate_entity_stat(&prop_src_id, StatType::BreakEffect, false, None)
                };
                if let Some(master_name) = self
                    .get_entity(&prop_src_id)
                    .filter(|e| e.is_memosprite)
                    .and_then(|e| e.master_name.clone())
                {
                    let master_be = self.calculate_entity_stat(&master_name, StatType::BreakEffect, false, None);
                    be = be.max(master_be);
                }
                let tgt_max_hp =
                    self.calculate_entity_stat(tid, StatType::MaxHpPercent, false, None);
                let (tgt_max_tough, tgt_is_boss) = self
                    .get_entity(tid)
                    .map(|e| (e.max_toughness, e.is_boss))
                    .unwrap_or((0.0, false));
                let pct_eff = raw_pct * hit_split;
                let base_val = if elem == "Quantum" && atk_type == "Pursued" {
                    let tough_mult = 0.5 + (tgt_max_tough / 120.0);
                    base_break * pct_eff * tough_mult * (1.0 + be)
                } else if elem == "Physical" && atk_type == "DOT" {
                    let tough_mult = 0.5 + (tgt_max_tough / 120.0);
                    let hp_ratio = if tgt_is_boss { 0.07 } else { 0.16 };
                    (tgt_max_hp * hp_ratio).min(2.0 * base_break * tough_mult) * (1.0 + be)
                } else {
                    base_break * pct_eff * (1.0 + be)
                };
                let extra_break_boost = dget("Attacker_BreakDamageExtraAddedRatio")
                    + self
                        .modifier_engine
                        .get_modifier_property_sum(&attacker_id, "BreakDamageExtraAddedRatio");
                let mut flat_v = base_val * (1.0 + extra_break_boost.max(-0.99));
                if base_mult_ratio > 0.0 {
                    flat_v *= base_mult_ratio;
                }
                if (perm_base_mult - 1.0).abs() > 1e-12 {
                    flat_v *= perm_base_mult;
                }
                (0.0, flat_v)
            } else {
                let added_pct = dget("AttackData_DamagePercentage");
                let added_flat = dget("AttackData_DamageValue");
                let mut em = dget("DamagePercentage") + added_pct * hit_split;
                let mut ef = dget("DamageValue") + added_flat * hit_split;
                if base_mult_ratio > 0.0 {
                    em *= base_mult_ratio;
                    ef *= base_mult_ratio;
                }
                if (perm_base_mult - 1.0).abs() > 1e-12
                    && !(final_formula == "ByBaseDamage" && raw_pct == 0.0)
                {
                    em *= perm_base_mult;
                    ef *= perm_base_mult;
                }
                if !extra_formula_type.is_empty() && extra_pct.abs() > 1e-12 {
                    let extra_stat_val = match extra_formula_type {
                        "ByDefence" => {
                            self.calculate_entity_stat(&prop_src_id, StatType::Def, false, None)
                        }
                        "ByMaxHP" => self.calculate_entity_stat(
                            &prop_src_id,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        ),
                        "ByAttack" => {
                            self.calculate_entity_stat(&prop_src_id, StatType::AtkBase, false, None)
                        }
                        _ => 0.0,
                    };
                    let mut extra_eff_pct = (if base_mult_ratio > 0.0 {
                        extra_pct * base_mult_ratio
                    } else {
                        extra_pct
                    }) * hit_split;
                    if (perm_base_mult - 1.0).abs() > 1e-12 {
                        extra_eff_pct *= perm_base_mult;
                    }
                    ef += extra_stat_val * extra_eff_pct;
                }
                (em, ef)
            };

            let bonus_cr = dget("Attacker_CriticalChanceBase")
                + dget("Attacker_CriticalChance")
                + dget("CriticalChance");
            let bonus_cd = dget("Attacker_CriticalDamageBase")
                + dget("Attacker_CriticalDamage")
                + dget("CriticalDamage");
            let bonus_dmg =
                dget("Attacker_AllDamageTypeAddedRatio") + dget("AllDamageTypeAddedRatio");
            let elem_pen_dd = elem_pen_key.as_deref().map(dget).unwrap_or(0.0);
            let bonus_rp = dget("Attacker_AllDamageTypePenetrate")
                + elem_pen_dd
                + dget("AllDamageTypePenetrate")
                - dget("Defender_AllDamageTypeResistance");
            let bonus_di = -dget("Defender_DefenceAddedRatio") + dget("DefenceIgnore");
            let bonus_vuln =
                dget("Defender_AllDamageTypeTakenRatio") + dget("AllDamageTypeTakenRatio");

            let eff_crit_rate = if let Some(&fixed_cr) = dd.get("Attacker_FixedCriticalChance") {
                fixed_cr
            } else {
                base_crit_rate + bonus_cr
            };
            let force_crit = if dget("AttackData_ForceCritical") > 0.0 {
                Some(true)
            } else {
                None
            };

            // Defender AllDamageReduce & AllDamageTypeResistance aggregation (combat_ops.py:900-910)
            let mut red_mult = 1.0;
            let def_red_dd = dget("Defender_AllDamageReduce");
            if def_red_dd > 0.0 {
                red_mult *= (1.0 - def_red_dd).max(0.0);
            }
            let mut tgt_res_mod = 0.0;
            for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                if let Some(m) = self.modifier_engine.get_modifier(uid) {
                    if !m.stats_detached {
                        if let Some(&m_red) = m.properties.get("AllDamageReduce") {
                            if m_red > 0.0 {
                                red_mult *= (1.0 - m_red).max(0.0);
                            }
                        }
                        if let Some(&m_res) = m.properties.get("AllDamageTypeResistance") {
                            tgt_res_mod += m_res;
                        }
                    }
                }
            }
            if dd
                .get("AttackData_ConstFinalDamage")
                .is_some_and(|&v| v <= 0.0)
            {
                red_mult = 0.0;
            }
            let combined_dmg_red = (1.0 - red_mult).max(0.0);

            let tgt_def_shred = self.calculate_entity_stat(
                tid,
                StatType::DefShred,
                false,
                if tgt_is_enemy {
                    None
                } else {
                    Some(StatusCategory::Debuff)
                },
            );
            let tgt_vuln =
                self.calculate_entity_stat(tid, StatType::Vulnerability, false, None) + bonus_vuln;
            let tgt_def_override = if !tgt_is_enemy {
                Some(self.calculate_entity_stat(tid, StatType::Def, false, None))
            } else {
                None
            };
            let base_res = if tgt_is_enemy {
                self.get_entity(tid)
                    .and_then(|e| e.damage_res.get(&elem).copied())
                    .unwrap_or(if has_weak { 0.0 } else { 0.20 })
            } else {
                0.0
            };

            let base_elation_pt = if let Some(&ov) = dd.get("AttackData_ElationPointNum") {
                ov
            } else if self.in_elation_time && !is_indirect {
                if self.elation_time_override_points > 0.0 {
                    self.elation_time_override_points
                } else {
                    self.elation_points
                }
            } else {
                let mut echo_pt = self.entity_property(&attacker_id, "ElationEchoPoint");
                if echo_pt <= 0.0 && prop_src_id != attacker_id {
                    echo_pt = self.entity_property(&prop_src_id, "ElationEchoPoint");
                }
                if echo_pt <= 0.0 && ctx.caster_id != attacker_id {
                    echo_pt = self.entity_property(&ctx.caster_id, "ElationEchoPoint");
                }
                if echo_pt > 0.0 {
                    echo_pt
                } else {
                    self.elation_points
                }
            };
            let elation_point_num = base_elation_pt + dget("AttackData_ElationPointNumDelta");
            let extra_elation = dget("Attacker_ElationDamageAddedRatio");
            let extra_elation_extra = dget("Attacker_ElationDamageExtraAddedRatio");

            let primary_mult = if !split_entries.is_empty() {
                eff_mult * split_self_ratio
            } else {
                eff_mult
            };
            let primary_flat = if !split_entries.is_empty() {
                eff_flat * split_self_ratio
            } else {
                eff_flat
            };
            let attacker_is_countdown = self
                .get_entity(&attacker_id)
                .map(|e| e.is_countdown || e.is_battle_event)
                .unwrap_or(false);
            let resolved_force_crit = if is_break_dmg || is_dot_dmg || is_phase1_pursued {
                Some(false)
            } else if force_crit.is_some() {
                force_crit
            } else if !self.crit_oracle_queues.is_empty() && !is_true_dmg && (attacker_is_enemy || attacker_is_countdown) {
                Some(false)
            } else if !self.crit_oracle_queues.is_empty() && !attacker_is_enemy && !is_true_dmg {
                let av_cents = (self.current_av * 100.0).round() as i64;
                let atk_base = self
                    .get_entity(&attacker_id)
                    .and_then(|e| {
                        if e.is_memosprite {
                            e.master_name.clone()
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| attacker_id.clone());
                let mut key = (av_cents, atk_base.clone());
                if !self.crit_oracle_queues.contains_key(&key) {
                    if let Some((prefix, _)) = atk_base.split_once('_') {
                        key = (av_cents, prefix.to_string());
                    }
                }
                if let Some(q) = self.crit_oracle_queues.get_mut(&key) {
                    if !q.is_empty() {
                        let ab_nm = ctx.ability_name.as_str();
                        let tgt_nm = tid.as_str();
                        let idx = q
                            .iter()
                            .position(|(_, ab, tgt)| ab == ab_nm && tgt == tgt_nm)
                            .or_else(|| q.iter().position(|(_, ab, _)| !ab_nm.is_empty() && ab == ab_nm))
                            .or_else(|| q.iter().position(|(_, _, tgt)| !tgt_nm.is_empty() && tgt == tgt_nm))
                            .unwrap_or(0);
                        let (gt_crit, _, _) = q.remove(idx);
                        if !gt_crit && eff_crit_rate < 0.9999 {
                            Some(false)
                        } else {
                            Some(true)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let dmg_input = DamageInput {
                base_stat,
                skill_multiplier: primary_mult,
                flat_damage: primary_flat,
                attacker_level,
                target_level: tgt_level,
                target_is_enemy: tgt_is_enemy,
                attacker_is_enemy,
                target_def_override: tgt_def_override,
                target_base_res: base_res + tgt_res_mod,
                target_is_broken: tgt_is_broken,
                toughness_dmg_reduction: tgt_tdr,
                in_deathrattle_bypass: tgt_dr_bypass,
                crit_rate: eff_crit_rate,
                crit_dmg: base_crit_dmg + bonus_cd,
                force_crit: resolved_force_crit,
                crit_mode: self.crit_mode,
                crit_roll: 0.99,
                dmg_boost: base_dmg_boost + bonus_dmg,
                target_def_shred: tgt_def_shred,
                attacker_def_ignore: base_def_ignore + bonus_di,
                res_pen: base_res_pen + bonus_rp,
                vuln: tgt_vuln,
                is_true_damage: is_true_dmg,
                ignore_dmg_boost: is_break_dmg,
                damage_type: if is_dot_dmg {
                    DamageType::DoT
                } else if is_break_dmg {
                    DamageType::Break
                } else {
                    DamageType::Direct
                },
                is_elation_dmg: is_elation,
                elation_val: base_elation + extra_elation,
                elation_extra_val: base_elation_extra + extra_elation_extra,
                elation_point_num,
                barrier_guarded: tgt_barrier,
                target_damage_reduction: combined_dmg_red,
                fatigue: self.calculate_entity_stat(&attacker_id, StatType::Fatigue, false, None),
                min_fatigue_ratio: 0.2,
            };

            let mut bd = calculate_damage(&dmg_input);
            let mut damage_blocked = false;
            if !is_true_dmg
                && (self.modifier_engine.has_behavior_flag(tid, "BlockDamage", None)
                    || (!is_dot_dmg
                        && self
                            .modifier_engine
                            .has_behavior_flag(tid, "BlockDamageExcludeDot", None)))
            {
                bd.final_damage = 0.0;
                damage_blocked = true;
                self.attack_blocked_targets.insert(tid.clone());
            }

            // Compute effective toughness damage (including ForceStanceDamage / IgnoreWeakness / already-broken)
            let tgt_can_stance = self
                .get_entity(tid)
                .is_some_and(|e| e.max_toughness > 0.0 && !e.toughness_locked);
            let (eff_toughness_dmg, can_reduce_stance) = if tgt_is_enemy
                && !tgt_barrier
                && !damage_blocked
                && !is_break_dmg
                && stance_val > 0.0
                && tgt_can_stance
            {
                let extra_stance_ratio = hit_ctx
                    .damage_data
                    .as_ref()
                    .and_then(|d| d.get("Attacker_StanceBreakAddedRatio").copied())
                    .unwrap_or(0.0);
                let break_eff =
                    self.calculate_entity_stat(&attacker_id, StatType::BreakEfficiency, false, None)
                        + extra_stance_ratio;
                let mut eff_amt = stance_val * (1.0 + break_eff);
                let elem_match = ignore_weakness || tgt_is_broken || has_weak;
                let mut can_red = elem_match && eff_amt > 0.0;
                if !elem_match
                    && eff_amt > 0.0
                    && self
                        .modifier_engine
                        .has_behavior_flag(&attacker_id, "ForceStanceDamage", None)
                {
                    let force_ratio = self
                        .modifier_engine
                        .get_modifier_property_max(&attacker_id, "ForceStanceBreakRatio")
                        .filter(|&v| v > 0.0)
                        .unwrap_or(1.0);
                    eff_amt *= force_ratio;
                    can_red = eff_amt > 0.0;
                }
                if can_red { (eff_amt, true) } else { (0.0, false) }
            } else {
                (0.0, false)
            };
            let mut actual_hp_loss = 0.0;
            let mut neg_hp_event_dmg = 0.0;
            let mut became_dead = false;
            let mut lock_hp_reached = false;
            let is_inf = self
                .get_entity(tid)
                .map(|e| e.is_infinite_hp || e.vm_phase_change_pending)
                .unwrap_or(true);
            let mut shd_absorbed = 0.0;
            let mut single_block_break_overflow: Option<f64> = None;
            let mut rem = if !is_inf {
                let (after_sb, sb_ov) = self.intercept_single_block_damage(tid, bd.final_damage, true)?;
                single_block_break_overflow = sb_ov;
                if after_sb > 0.0 {
                    let (abs, after_shd) = self.absorb_entity_shield(tid, after_sb, true)?;
                    shd_absorbed = abs;
                    if after_shd > 0.0 {
                        self.intercept_team_block_damage(tid, after_shd)?
                    } else {
                        0.0
                    }
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let mut hit_cap = if let Some(ov) = single_block_break_overflow {
                ov
            } else if self.get_entity(tid).is_some_and(|e| e.barrier_guarded) {
                0.0
            } else {
                (bd.final_damage - shd_absorbed).max(0.0)
            };
            total_captured += hit_cap;
            let shared_main_alive = self
                .hp_shared_groups
                .get(tid)
                .filter(|mid| mid.as_str() != tid.as_str())
                .is_some_and(|mid| self.get_entity(mid).is_some_and(|m| m.current_hp > 0.0));
            let mut should_fire_mortal = false;
            let mut phase_floor: f64 = 0.0;
            let mut limbo_triggered = false;
            let mut can_apply_dmg = false;
            if shared_main_alive && !is_inf && rem > 0.0 {
                actual_hp_loss = self.propagate_hp_shared_group_with_floor(
                    tid,
                    rem,
                    &attacker_id,
                    is_nonlethal,
                )?;
            } else {
                if let Some(te) = self.get_entity_mut(tid) {
                    if !te.is_infinite_hp && !te.vm_phase_change_pending {
                        can_apply_dmg = true;
                        let hp_floor = te.min_locked_hp_floor();
                        let before_hp = te.current_hp;
                        if is_nonlethal {
                            let nonlethal_floor = before_hp.min(1.0);
                            phase_floor = phase_floor.max(nonlethal_floor);
                            rem = rem.min((before_hp - nonlethal_floor).max(0.0));
                        }
                        if hp_floor > 0.0
                            && before_hp >= hp_floor - 1e-6
                            && before_hp - rem < hp_floor - 1e-6
                        {
                            lock_hp_reached = true;
                            rem = (before_hp - hp_floor).max(0.0);
                        }
                        if !is_nonlethal && te.is_enemy && rem > 0.0 && before_hp > 0.0 && before_hp - rem <= 0.0 {
                            if te.monster_phase.max(1) < te.max_phase.max(1) {
                                phase_floor = 1.0;
                                te.vm_limbo_pending = true;
                                limbo_triggered = true;
                            } else {
                                should_fire_mortal = true;
                            }
                        }
                    }
                }
                if should_fire_mortal {
                    let mut mortal_ctx = ExecutionContext::new(tid, "");
                    mortal_ctx.param_entity_id = Some(tid.clone());
                    mortal_ctx.change_value = rem;
                    mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                    self.dispatch_event("OnBeforeMortallyWonded", Some(tid), &mut mortal_ctx)?;
                }
                if can_apply_dmg {
                    if let Some(te) = self.get_entity_mut(tid) {
                        let hp_floor = te.min_locked_hp_floor().max(phase_floor);
                        let before_hp = te.current_hp;
                        if !te.is_enemy
                            && te.negative_hp_enabled
                            && rem > 0.0
                            && before_hp > 0.0
                            && before_hp - rem < before_hp.min(1.0)
                        {
                            let neg_floor = before_hp.min(1.0).max(hp_floor);
                            te.current_hp = neg_floor;
                            actual_hp_loss = (before_hp - neg_floor).max(0.0);
                            let overflow = (rem - actual_hp_loss).max(0.0);
                            if overflow > 0.0 {
                                te.negative_hp += overflow;
                            }
                            if actual_hp_loss == 0.0 {
                                neg_hp_event_dmg = rem;
                            }
                        } else {
                            te.current_hp = (te.current_hp - rem).max(hp_floor);
                            actual_hp_loss = (before_hp - te.current_hp).max(0.0);
                            if before_hp > 0.0 && te.current_hp <= 0.0 {
                                became_dead = true;
                            }
                        }
                    }
                }
                if lock_hp_reached {
                    let mut lock_ctx = ExecutionContext::new(tid, "");
                    lock_ctx.param_entity_id = Some(tid.clone());
                    self.dispatch_event("OnLockHPThresholdReached", Some(tid), &mut lock_ctx)?;
                }
                if actual_hp_loss > 0.0 {
                    self.sync_hp_shared_subtargets(tid);
                }
            }
            if became_dead {
                if self.modifier_engine.has_behavior_flag(tid, "Deathrattle", None) {
                    if let Some(te) = self.get_entity_mut(tid) {
                        te.in_deathrattle_limbo = true;
                    }
                }
                if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
                    self.pending_dying_entities.push((tid.clone(), attacker_id.clone()));
                }
            }
            if actual_hp_loss > 0.0 {
                self.emit_hp_change(tid, -actual_hp_loss, Some(&attacker_id), &atk_type, true)?;
            } else if neg_hp_event_dmg > 0.0 {
                self.emit_hp_change(tid, -neg_hp_event_dmg, Some(&attacker_id), &atk_type, true)?;
            }
            if limbo_triggered {
                self.trigger_or_defer_limbo(tid, &attacker_id)?;
            }

            last_attacker_is_enemy = attacker_is_enemy;
            // Enemy hit energy gain for ally targets
            if attacker_is_enemy
                && !tgt_is_enemy
                && !is_true_dmg
                && !is_dot_dmg
                && target_was_alive
                && sp_hit_ratio > 0.0
            {
                let sp_base = self.resolve_enemy_sp_hit_base(&attacker_id, &ctx.ability_name);
                let sp_hit = sp_base * sp_hit_ratio * hit_split;
                if sp_hit > 0.0 {
                    let energy_tid = self
                        .get_entity(tid)
                        .and_then(|e| {
                            if e.is_memosprite {
                                e.master_name.clone()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| tid.clone());
                    let can_gain = self
                        .get_entity(&energy_tid)
                        .is_some_and(|e| !e.uses_special_sp);
                    if can_gain {
                        let tgt_err = self.calculate_entity_stat(&energy_tid, StatType::Err, false, None);
                        if let Some(te) = self.get_entity_mut(&energy_tid) {
                            te.energy = (te.energy + sp_hit * tgt_err).clamp(0.0, te.max_energy);
                        }
                    }
                }
            }

            if bd.final_damage > 0.0 || bd.base_dmg > 0.0 || !split_entries.is_empty() {
                self.damage_log.push(DamageEventRecord {
                    av: self.current_av,
                    attacker_id: attacker_id.clone(),
                    target_id: tid.clone(),
                    ability_name: ctx.ability_name.clone(),
                    element: elem.clone(),
                    skill_type: ctx.current_skill_type.clone(),
                    attack_type: if is_break_dmg && !is_dot_dmg {
                        "Break".to_string()
                    } else {
                        atk_type.clone()
                    },
                    toughness_damage: eff_toughness_dmg,
                    is_dot: is_dot_dmg,
                    breakdown: bd,
                });
            }

            // Apply toughness reduction, Weakness Break, and Exo-Toughness (Red Stance) pipeline
            if can_reduce_stance && eff_toughness_dmg > 0.0 {
                let break_dmg_sum = self.apply_toughness_reduction(
                    &attacker_id,
                    tid,
                    &elem,
                    eff_toughness_dmg,
                    &ctx.ability_name,
                    bh_span,
                )?;
                hit_cap += break_dmg_sum;
                total_captured += break_dmg_sum;
            }

            for (st_ids, st_ratio) in split_entries {
                if st_ratio > 1e-9 {
                    let mut sp_tpl = dmg_input.clone();
                    sp_tpl.skill_multiplier = eff_mult * st_ratio;
                    sp_tpl.flat_damage = eff_flat * st_ratio;
                    deferred_splits.push((st_ids, st_ratio, sp_tpl));
                }
            }

            if apc_deferred_this_hit {
                self.modifier_engine.active_hit_order_cutoff = prev_hit_cutoff;
                self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                if self.apc_defer_depth == 0 {
                    self.flush_dirty_apc()?;
                }
            }

            if let Some(dmap) = hit_ctx.damage_data.as_mut() {
                dmap.insert("IsCrit".to_string(), if bd.is_crit { 1.0 } else { 0.0 });
                dmap.insert("FinalDamage".to_string(), hit_cap);
                dmap.insert("Result_FinalDamageBase".to_string(), hit_cap);
            }
            if !is_true_dmg && !is_nested_sub {
                self.dispatch_event("OnAfterHit", Some(&attacker_id), &mut hit_ctx)?;
                let mut lah_ctx = hit_ctx.clone();
                lah_ctx.param_entity_id = Some(attacker_id.clone());
                lah_ctx.param_entity2_id = Some(tid.clone());
                self.dispatch_event("OnListenAfterHit", None, &mut lah_ctx)?;
                if !is_additional_dmg {
                    let mut abh_ctx = hit_ctx.clone();
                    abh_ctx.param_entity_id = Some(attacker_id.clone());
                    self.dispatch_event("OnAfterBeingHit", Some(tid), &mut abh_ctx)?;
                    let mut labh_ctx = hit_ctx.clone();
                    labh_ctx.param_entity_id = Some(tid.clone());
                    labh_ctx.param_entity2_id = Some(attacker_id.clone());
                    self.dispatch_event("OnListenAfterBeingHit", None, &mut labh_ctx)?;
                }
            }
            let mut abha_ctx = hit_ctx.clone();
            abha_ctx.param_entity_id = Some(attacker_id.clone());
            self.dispatch_event("OnAfterBeingHitAll", Some(tid), &mut abha_ctx)?;
            let mut labha_ctx = abha_ctx;
            labha_ctx.param_entity_id = Some(tid.clone());
            labha_ctx.param_entity2_id = Some(attacker_id.clone());
            self.dispatch_event("OnListenAfterBeingHitAll", None, &mut labha_ctx)?;
            if !is_true_dmg {
                self.dispatch_event("OnAfterHitAll", Some(&attacker_id), &mut hit_ctx)?;
            }
        }

        // Resolve deferred HitDamageSplit secondary targets
        for (st_ids, _st_ratio, sp_tpl) in deferred_splits {
            for st_id in st_ids {
                let Some((st_level, st_is_enemy, st_is_broken, st_tdr, st_barrier, st_has_weak)) = self
                    .get_entity(&st_id)
                    .map(|e| {
                        let hw = !elem.is_empty()
                            && e.weaknesses.iter().any(|w| normalize_element(w) == elem);
                        (
                            e.level,
                            e.is_enemy,
                            e.is_broken,
                            e.toughness_dmg_reduction,
                            e.barrier_guarded,
                            hw,
                        )
                    })
                else {
                    continue;
                };
                let mut sp_input = sp_tpl.clone();
                sp_input.target_level = st_level;
                sp_input.target_is_enemy = st_is_enemy;
                sp_input.target_is_broken = st_is_broken;
                sp_input.toughness_dmg_reduction = st_tdr;
                sp_input.barrier_guarded = st_barrier;
                let mut st_red_mult: f64 = 1.0;
                let mut st_res_mod: f64 = 0.0;
                if !is_true_dmg {
                    let mut st_ctx = ExecutionContext::new(&attacker_id, &ctx.ability_name);
                    st_ctx.param_entity_id = Some(attacker_id.clone());
                    st_ctx.current_attack_type = atk_type.clone();
                    st_ctx.damage_data = Some(FxHashMap::default());
                    st_ctx.damage_tags = damage_tags.clone();
                    self.dispatch_event("OnBeforeBeingHitAll", Some(&st_id), &mut st_ctx)?;
                    if let Some(sdd) = st_ctx.damage_data.as_ref() {
                        let sg = |k: &str| sdd.get(k).copied().unwrap_or(0.0);
                        sp_input.dmg_boost += sg("Attacker_AllDamageTypeAddedRatio");
                        sp_input.attacker_def_ignore -= sg("Defender_DefenceAddedRatio");
                        sp_input.crit_dmg += sg("Attacker_CriticalDamageBase") + sg("Attacker_CriticalDamage");
                        let bmr = sg("Attacker_BaseDamageMultiRatio");
                        if bmr > 0.0 {
                            sp_input.skill_multiplier *= bmr;
                            sp_input.flat_damage *= bmr;
                        }
                        sp_input.elation_val += sg("Attacker_ElationDamageAddedRatio");
                        sp_input.elation_extra_val += sg("Attacker_ElationDamageExtraAddedRatio");
                        sp_input.elation_point_num += sg("AttackData_ElationPointNumDelta");
                        st_res_mod += sg("Defender_AllDamageTypeResistance");
                        let sdr = sg("Defender_AllDamageReduce");
                        if sdr > 0.0 {
                            st_red_mult *= (1.0 - sdr).max(0.0);
                        }
                        sp_input.vuln = self.calculate_entity_stat(&st_id, StatType::Vulnerability, false, None)
                            + sg("Defender_AllDamageTypeTakenRatio");
                    }
                    for uid in self.modifier_engine.get_owner_modifier_uids(&st_id, None) {
                        if let Some(m) = self.modifier_engine.get_modifier(uid) {
                            if !m.stats_detached {
                                if let Some(&mr) = m.properties.get("AllDamageReduce") {
                                    if mr > 0.0 {
                                        st_red_mult *= (1.0 - mr).max(0.0);
                                    }
                                }
                                if let Some(&mres) = m.properties.get("AllDamageTypeResistance") {
                                    st_res_mod += mres;
                                }
                            }
                        }
                    }
                } else {
                    sp_input.vuln = self.calculate_entity_stat(&st_id, StatType::Vulnerability, false, None);
                }
                sp_input.target_damage_reduction = (1.0 - st_red_mult).max(0.0);
                sp_input.target_def_shred = self.calculate_entity_stat(
                    &st_id,
                    StatType::DefShred,
                    false,
                    if st_is_enemy { None } else { Some(StatusCategory::Debuff) },
                );
                sp_input.target_def_override = if !st_is_enemy {
                    Some(self.calculate_entity_stat(&st_id, StatType::Def, false, None))
                } else {
                    None
                };
                let st_base_res = if st_is_enemy {
                    self.get_entity(&st_id)
                        .and_then(|e| e.damage_res.get(&elem).copied())
                        .unwrap_or(if st_has_weak { 0.0 } else { 0.20 })
                } else {
                    0.0
                };
                sp_input.target_base_res = st_base_res + st_res_mod;
                if !self.crit_oracle_queues.is_empty()
                    && !attacker_is_enemy
                    && !is_true_dmg
                    && !is_break_dmg
                    && !is_dot_dmg
                    && !is_phase1_pursued
                    && !self
                        .get_entity(&attacker_id)
                        .is_some_and(|e| e.is_countdown || e.is_battle_event)
                {
                    let av_cents = (self.current_av * 100.0).round() as i64;
                    let atk_base = self
                        .get_entity(&attacker_id)
                        .and_then(|e| {
                            if e.is_memosprite {
                                e.master_name.clone()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| attacker_id.clone());
                    let mut key = (av_cents, atk_base.clone());
                    if !self.crit_oracle_queues.contains_key(&key) {
                        if let Some((prefix, _)) = atk_base.split_once('_') {
                            key = (av_cents, prefix.to_string());
                        }
                    }
                    if let Some(q) = self.crit_oracle_queues.get_mut(&key) {
                        if !q.is_empty() {
                            let ab_nm = ctx.ability_name.as_str();
                            let tgt_nm = st_id.as_str();
                            let idx = q
                                .iter()
                                .position(|(_, ab, tgt)| ab == ab_nm && tgt == tgt_nm)
                                .or_else(|| q.iter().position(|(_, ab, _)| !ab_nm.is_empty() && ab == ab_nm))
                                .or_else(|| q.iter().position(|(_, _, tgt)| !tgt_nm.is_empty() && tgt == tgt_nm))
                                .unwrap_or(0);
                            let (gt_crit, _, _) = q.remove(idx);
                            if !gt_crit && sp_input.crit_rate < 0.9999 {
                                sp_input.force_crit = Some(false);
                            } else {
                                sp_input.force_crit = Some(true);
                            }
                        }
                    }
                }
                let sp_bd = calculate_damage(&sp_input);
                let mut sp_actual_loss = 0.0;
                let mut sp_became_dead = false;
                let mut sp_shd_absorbed = 0.0;
                let is_inf = self
                    .get_entity(&st_id)
                    .map(|e| e.is_infinite_hp || e.vm_phase_change_pending)
                    .unwrap_or(true);
                let sp_rem = if !is_inf {
                    let (absorbed, after_shd) = self.absorb_entity_shield(&st_id, sp_bd.final_damage, true)?;
                    sp_shd_absorbed = absorbed;
                    if after_shd > 0.0 {
                        self.intercept_team_block_damage(&st_id, after_shd)?
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                if !st_barrier {
                    total_captured += (sp_bd.final_damage - sp_shd_absorbed).max(0.0);
                }
                let sp_shared_main_alive = self
                    .hp_shared_groups
                    .get(&st_id)
                    .filter(|mid| mid.as_str() != st_id.as_str())
                    .is_some_and(|mid| self.get_entity(mid).is_some_and(|m| m.current_hp > 0.0));
                let mut sp_limbo_triggered = false;
                let mut sp_lock_hp_reached = false;
                if sp_shared_main_alive && !is_inf && sp_rem > 0.0 {
                    sp_actual_loss = self.propagate_hp_shared_group(&st_id, sp_rem, &attacker_id)?;
                } else {
                    let mut sp_should_fire_mortal = false;
                    let mut sp_phase_floor: f64 = 0.0;
                    let mut sp_can_apply = false;
                    let mut rem = sp_rem;
                    if let Some(te) = self.get_entity_mut(&st_id) {
                        if !te.is_infinite_hp && !te.vm_phase_change_pending {
                            sp_can_apply = true;
                            let locked_floor = te.min_locked_hp_floor();
                            let before_hp = te.current_hp;
                            if locked_floor > 0.0
                                && before_hp >= locked_floor - 1e-6
                                && before_hp - rem < locked_floor - 1e-6
                            {
                                sp_lock_hp_reached = true;
                                rem = (before_hp - locked_floor).max(0.0);
                            }
                            if te.is_enemy && rem > 0.0 && before_hp > 0.0 && before_hp - rem <= 0.0 {
                                if te.monster_phase.max(1) < te.max_phase.max(1) {
                                    sp_phase_floor = 1.0;
                                    te.vm_limbo_pending = true;
                                    sp_limbo_triggered = true;
                                } else {
                                    sp_should_fire_mortal = true;
                                }
                            }
                        }
                    }
                    if sp_should_fire_mortal {
                        let mut mortal_ctx = ExecutionContext::new(&st_id, "");
                        mortal_ctx.param_entity_id = Some(st_id.clone());
                        mortal_ctx.change_value = rem;
                        mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                        self.dispatch_event("OnBeforeMortallyWonded", Some(&st_id), &mut mortal_ctx)?;
                    }
                    if sp_can_apply {
                        if let Some(te) = self.get_entity_mut(&st_id) {
                            let locked_floor = te.min_locked_hp_floor();
                            let hp_floor = locked_floor.max(sp_phase_floor);
                            let before_hp = te.current_hp;
                            if locked_floor > 0.0
                                && before_hp >= locked_floor - 1e-6
                                && before_hp - rem < locked_floor - 1e-6
                            {
                                sp_lock_hp_reached = true;
                            }
                            te.current_hp = (te.current_hp - rem).max(hp_floor);
                            sp_actual_loss = (before_hp - te.current_hp).max(0.0);
                            if before_hp > 0.0 && te.current_hp <= 0.0 {
                                sp_became_dead = true;
                            }
                        }
                    }
                }
                if sp_lock_hp_reached {
                    let mut lock_ctx = ExecutionContext::new(&st_id, "");
                    lock_ctx.param_entity_id = Some(st_id.clone());
                    self.dispatch_event("OnLockHPThresholdReached", Some(&st_id), &mut lock_ctx)?;
                }
                if sp_actual_loss > 0.0 {
                    if !sp_shared_main_alive {
                        self.sync_hp_shared_subtargets(&st_id);
                    }
                    self.emit_hp_change(&st_id, -sp_actual_loss, Some(&attacker_id), &atk_type, true)?;
                }
                if sp_limbo_triggered {
                    self.trigger_or_defer_limbo(&st_id, &attacker_id)?;
                }
                if sp_became_dead {
                    if self.modifier_engine.has_behavior_flag(&st_id, "Deathrattle", None) {
                        if let Some(te) = self.get_entity_mut(&st_id) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == &st_id) {
                        self.pending_dying_entities.push((st_id.clone(), attacker_id.clone()));
                    }
                }
                if sp_bd.final_damage > 0.0 {
                    self.damage_log.push(DamageEventRecord {
                        av: self.current_av,
                        attacker_id: attacker_id.clone(),
                        target_id: st_id.clone(),
                        ability_name: ctx.ability_name.clone(),
                        element: elem.clone(),
                        skill_type: ctx.current_skill_type.clone(),
                        attack_type: if is_break_dmg && !is_dot_dmg {
                            "Break".to_string()
                        } else {
                            atk_type.clone()
                        },
                        toughness_damage: 0.0,
                        is_dot: is_dot_dmg,
                        breakdown: sp_bd,
                    });
                }
            }
        }

        // Ally primary hit energy gain (once per DamageByAttackProperty)
        if any_alive_target_hit
            && !is_true_dmg
            && !is_dot_dmg
            && !is_additional_dmg
            && !is_indirect
            && !self.in_after_attack
            && !last_attacker_is_enemy
            && !self.skill_sp_explicit_modify_granted
            && sp_hit_ratio > 0.0
        {
            let ep_tid = self
                .get_entity(&attacker_id)
                .and_then(|ae| {
                    if ae.is_memosprite && ae.max_energy <= 0.0 {
                        ae.master_name.clone()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| attacker_id.clone());
            let can_gain = self
                .get_entity(&ep_tid)
                .is_some_and(|e| !e.uses_special_sp);
            if can_gain {
                let err = self.calculate_entity_stat(&ep_tid, StatType::Err, false, None);
                if let Some(act_sp_base) = self.active_skill_sp_base {
                    if act_sp_base > 0.0 {
                        let gain = act_sp_base * sp_hit_ratio * hit_split * err;
                        if let Some(ae) = self.get_entity_mut(&ep_tid) {
                            ae.energy = (ae.energy + gain).clamp(0.0, ae.max_energy);
                        }
                        self.skill_sp_ratio_granted = true;
                    }
                } else {
                    let gain = sp_hit_ratio * err;
                    if let Some(ae) = self.get_entity_mut(&ep_tid) {
                        ae.energy = (ae.energy + gain).clamp(0.0, ae.max_energy);
                    }
                }
            }
        }

        let mut after_ctx = prep_ctx;
        let mut final_dd = base_ddata.clone();
        final_dd.insert("FinalDamage".to_string(), total_captured);
        final_dd.insert("Result_FinalDamageBase".to_string(), total_captured);
        after_ctx.damage_data = Some(final_dd);
        if !is_true_dmg {
            let mut laha_ctx = after_ctx.clone();
            laha_ctx.param_entity_id = Some(attacker_id.clone());
            self.dispatch_event("OnListenAfterHitAll", None, &mut laha_ctx)?;
        }
        if is_primary_attack {
            let merged_targets = self
                .attack_targets_by_attacker
                .get(&attacker_id)
                .cloned()
                .unwrap_or_else(|| targets.clone());
            let same_attacker = self
                .pending_after_attack
                .as_ref()
                .is_some_and(|p| p.attacker_id == attacker_id);
            if same_attacker {
                if let Some(p) = self.pending_after_attack.as_mut() {
                    p.total_damage += total_captured;
                    for tid in merged_targets {
                        if !p.target_ids.contains(&tid) {
                            p.target_ids.push(tid);
                        }
                    }
                }
            } else {
                if self.pending_after_attack.is_some() {
                    self.settle_attack_boundary()?;
                }
                self.pending_after_attack = Some(PendingAfterAttack {
                    attacker_id: attacker_id.clone(),
                    ability_name: ctx.ability_name.clone(),
                    target_ids: merged_targets,
                    attack_type: atk_type,
                    skill_type: ctx.current_skill_type.clone(),
                    total_damage: total_captured,
                    base_ddata,
                });
            }
            if self.attack_scope_depth == 0 {
                self.settle_attack_boundary()?;
            }
        }
        Ok(())
    }

    fn apply_toughness_reduction(
        &mut self,
        attacker_id: &str,
        tid: &str,
        elem: &str,
        eff_toughness_dmg: f64,
        ability_name: &str,
        bh_span: Option<(u64, u64)>,
    ) -> Result<f64, String> {
        let (is_broken_pre, is_red_active_pre, planned_bar) = self
            .get_entity(tid)
            .map(|e| {
                let brk = e.is_broken;
                let red = brk && e.red_stance_active && e.current_red_stance > 0.0;
                let bar = if red {
                    e.current_red_stance
                } else if brk {
                    0.0
                } else {
                    e.current_toughness
                };
                (brk, red, bar)
            })
            .unwrap_or((false, false, 0.0));
        let _ = (is_broken_pre, is_red_active_pre);

        let mut st_ctx = ExecutionContext::new(tid, ability_name);
        st_ctx.param_entity_id = Some(attacker_id.to_string());
        st_ctx.change_value = planned_bar.min(eff_toughness_dmg);
        st_ctx.change_value2 = eff_toughness_dmg;
        self.dispatch_event("OnBeforeBeingStanceDamage", Some(tid), &mut st_ctx)?;

        let mut rem_amount = eff_toughness_dmg;
        let break_loop_start_order = self.modifier_engine.next_order_snapshot();
        let mut did_normal_break_this_hit = false;
        let mut total_break_dmg = 0.0;

        for brk_iter in 0..8 {
            if rem_amount <= 1e-9 {
                break;
            }
            if brk_iter > 0
                && self
                    .get_entity(tid)
                    .is_some_and(|e| e.current_hp <= 0.0)
            {
                break;
            }
            let in_red = self.get_entity(tid).is_some_and(|e| e.is_broken);
            let (overflow, is_red_stance_break, was_already_broken, is_sub_stance) = if in_red {
                let Some(te) = self.get_entity_mut(tid) else {
                    break;
                };
                if te.current_hp <= 0.0 || !(te.red_stance_active && te.current_red_stance > 0.0) {
                    break;
                }
                let cur_bar = te.current_red_stance;
                let cut = cur_bar.min(rem_amount);
                let ov = (rem_amount - cut).max(0.0);
                te.current_red_stance = (cur_bar - cut).max(0.0);
                rem_amount = 0.0;
                if te.current_red_stance > 0.0 {
                    break;
                }
                te.red_stance_count = (te.red_stance_count - 1).max(0);
                if te.red_stance_count > 0 && te.max_red_stance > 0.0 {
                    te.current_red_stance = (te.max_red_stance - ov).max(0.0);
                    te.red_stance_active = true;
                    rem_amount = if te.current_red_stance > 0.0 {
                        0.0
                    } else {
                        ov - te.max_red_stance
                    };
                } else {
                    te.red_stance_active = false;
                    te.current_red_stance = 0.0;
                }
                (ov, true, true, false)
            } else {
                let Some(te) = self.get_entity_mut(tid) else {
                    break;
                };
                if te.current_toughness <= 0.0 {
                    break;
                }
                let cut = te.current_toughness.min(rem_amount);
                let ov = (rem_amount - cut).max(0.0);
                te.current_toughness = (te.current_toughness - cut).max(0.0);
                if te.current_toughness <= 1e-6 {
                    te.current_toughness = 0.0;
                }
                if te.current_toughness > 0.0 {
                    break;
                }
                let cur_sc = te.current_stance_count.max(1);
                if cur_sc > 1 {
                    te.current_stance_count = cur_sc - 1;
                    te.current_toughness = (te.max_toughness - ov).max(0.0);
                    rem_amount = if te.current_toughness <= 1e-6 && ov > te.max_toughness {
                        ov - te.max_toughness
                    } else {
                        0.0
                    };
                    (ov, false, false, true)
                } else {
                    te.current_stance_count = 0;
                    te.is_broken = true;
                    te.delay_action(0.25);
                    let pushed_back = te.distance_remaining > 1e-6;
                    if pushed_back {
                        self.ready_queue.retain(|n| n != tid);
                        self.natural_due_names.remove(tid);
                    }
                    rem_amount = ov;
                    (ov, false, false, false)
                }
            };

            // Dispatch OnBeforeBeingBreak (skipped on sub-stance bar depletion)
            if !is_sub_stance {
                let mut bbb_ctx = ExecutionContext::new(tid, ability_name);
                bbb_ctx.param_entity_id = Some(attacker_id.to_string());
                self.dispatch_event("OnBeforeBeingBreak", Some(tid), &mut bbb_ctx)?;
            }

            // Compute Weakness Break damage (matching simulator/effects.py:512-668)
            let (atk_lvl, atk_is_memo, atk_master) = self
                .get_entity(attacker_id)
                .map(|e| (e.level, e.is_memosprite, e.master_name.clone()))
                .unwrap_or((80, false, None));
            let base_break = crate::damage::avatar_break_base_damage(atk_lvl);
            let elem_mult = match elem {
                "Physical" | "Fire" => 2.0,
                "Wind" => 1.5,
                "Quantum" | "Imaginary" => 0.5,
                _ => 1.0,
            };

            let mut be = self.calculate_entity_stat(attacker_id, StatType::BreakEffect, false, None);
            if atk_is_memo {
                if let Some(ref m_name) = atk_master {
                    let m_be = self.calculate_entity_stat(m_name, StatType::BreakEffect, false, None);
                    if m_be > be {
                        be = m_be;
                    }
                }
            }
            if let Some((bh_lo, bh_hi)) = bh_span {
                for uid in self.modifier_engine.get_owner_modifier_uids(attacker_id, None) {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        if !m.stats_detached && m.spawn_order >= bh_lo && m.spawn_order < bh_hi {
                            be -= m.properties.get("BreakDamageAddedRatioBase").copied().unwrap_or(0.0);
                            be -= m.properties.get("BreakDamageAddedRatio").copied().unwrap_or(0.0);
                        }
                    }
                }
            }
            be = crate::status::snap_break_effect(be);

            let (max_toughness, tgt_lvl, tgt_is_enemy, base_res, base_tdr, tgt_is_boss) = self
                .get_entity(tid)
                .map(|e| {
                    let br = e.damage_res.get(elem).copied().unwrap_or(0.0);
                    (e.max_toughness, e.level, e.is_enemy, br, e.toughness_dmg_reduction, e.is_boss)
                })
                .unwrap_or((0.0, 100, true, 0.0, 0.10, false));
            let tough_mult = 0.5 + (max_toughness / 120.0);
            let def_shred = self.calculate_entity_stat(tid, StatType::DefShred, false, None);
            let mut def_ignore = self.calculate_entity_stat(attacker_id, StatType::DefShred, false, None);
            let mut res_pen = self.calculate_entity_stat(attacker_id, StatType::ResPen, false, None);
            let mut vuln = self.calculate_entity_stat(tid, StatType::Vulnerability, false, None);
            if did_normal_break_this_hit && is_red_stance_break {
                for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        if !m.stats_detached && m.spawn_order >= break_loop_start_order {
                            vuln -= m.properties.get("AllDamageTypeTakenRatio").copied().unwrap_or(0.0);
                        }
                    }
                }
            }
            let mut red_mult = 1.0_f64;
            let mut vm_base_multi = 1.0_f64;
            let mut extra_break_boost = 0.0_f64;

            // Collect attacker OnBeforeHitAll / OnListenBeforeHitAll for ElementDamage
            {
                let mut brk_dmeta: FxHashMap<String, String> = FxHashMap::default();
                brk_dmeta.insert("Element".to_string(), elem.to_string());
                brk_dmeta.insert("CustomName".to_string(), String::new());
                let mut brk_hit_ctx = ExecutionContext::new(attacker_id, ability_name);
                brk_hit_ctx.param_entity_id = Some(tid.to_string());
                brk_hit_ctx.attack_target_ids = vec![tid.to_string()];
                brk_hit_ctx.current_attack_type = "ElementDamage".to_string();
                brk_hit_ctx.damage_data = Some(FxHashMap::default());
                brk_hit_ctx.damage_meta = Some(brk_dmeta.clone());
                self.dispatch_event("OnBeforeHitAll", Some(attacker_id), &mut brk_hit_ctx)?;
                let mut lbha_ctx = brk_hit_ctx.clone();
                lbha_ctx.param_entity_id = Some(attacker_id.to_string());
                lbha_ctx.param_entity2_id = Some(tid.to_string());
                self.dispatch_event("OnListenBeforeHitAll", None, &mut lbha_ctx)?;
                let dd = lbha_ctx
                    .damage_data
                    .as_ref()
                    .or(brk_hit_ctx.damage_data.as_ref());
                if let Some(dd) = dd {
                    let dget = |k: &str| dd.get(k).copied().unwrap_or(0.0);
                    def_ignore += -dget("Defender_DefenceAddedRatio");
                    let elem_pen = element_penetrate_prop(elem)
                        .map(|p| dget(&format!("Attacker_{p}")))
                        .unwrap_or(0.0);
                    res_pen += dget("Attacker_AllDamageTypePenetrate") + elem_pen;
                    res_pen += self.modifier_engine.get_element_res_pen(attacker_id, elem);
                    res_pen -= dget("Defender_AllDamageTypeResistance");
                    vuln += dget("Defender_AllDamageTypeTakenRatio");
                    vuln += dget("Defender_BreakDamageTakenRatio");
                    let atk_bmr = dget("Attacker_BaseDamageMultiRatio");
                    if atk_bmr != 0.0 {
                        vm_base_multi *= atk_bmr;
                    }
                    extra_break_boost += dget("Attacker_BreakDamageExtraAddedRatio");
                    let atk_def_red = dget("Defender_AllDamageReduce");
                    if atk_def_red > 0.0 {
                        red_mult *= (1.0 - atk_def_red).max(0.0);
                    }
                    if dd
                        .get("AttackData_ConstFinalDamage")
                        .is_some_and(|&v| v <= 0.0)
                    {
                        red_mult = 0.0;
                    }
                } else {
                    res_pen += self.modifier_engine.get_element_res_pen(attacker_id, elem);
                }
            }
            for uid in self.modifier_engine.get_owner_modifier_uids(attacker_id, None) {
                if let Some(m) = self.modifier_engine.get_modifier(uid) {
                    if !m.stats_detached {
                        extra_break_boost += m
                            .properties
                            .get("BreakDamageExtraAddedRatio")
                            .copied()
                            .unwrap_or(0.0);
                    }
                }
            }
            vm_base_multi *= self.modifier_engine.get_base_damage_multi_ratio(attacker_id);

            // Collect target OnBeforeBeingHitAll & static defender modifiers
            if tgt_is_enemy {
                let mut tgt_dmeta: FxHashMap<String, String> = FxHashMap::default();
                tgt_dmeta.insert("Element".to_string(), elem.to_string());
                tgt_dmeta.insert("CustomName".to_string(), String::new());
                let mut tgt_hit_ctx = ExecutionContext::new(tid, ability_name);
                tgt_hit_ctx.param_entity_id = Some(attacker_id.to_string());
                tgt_hit_ctx.current_attack_type = "ElementDamage".to_string();
                tgt_hit_ctx.damage_data = Some(FxHashMap::default());
                tgt_hit_ctx.damage_meta = Some(tgt_dmeta);
                self.dispatch_event("OnBeforeBeingHitAll", Some(tid), &mut tgt_hit_ctx)?;
                let mut tgt_res_mod = 0.0;
                if let Some(tdd) = tgt_hit_ctx.damage_data.as_ref() {
                    let tdget = |k: &str| tdd.get(k).copied().unwrap_or(0.0);
                    vuln += tdget("Defender_AllDamageTypeTakenRatio");
                    vuln += tdget("Defender_BreakDamageTakenRatio");
                    def_ignore += -tdget("Defender_DefenceAddedRatio");
                    let t_elem_pen = element_penetrate_prop(elem)
                        .map(|p| tdget(&format!("Attacker_{p}")))
                        .unwrap_or(0.0);
                    res_pen += tdget("Attacker_AllDamageTypePenetrate") + t_elem_pen;
                    let tgt_bmr = tdget("Attacker_BaseDamageMultiRatio");
                    if tgt_bmr != 0.0 {
                        vm_base_multi *= tgt_bmr;
                    }
                    extra_break_boost += tdget("Attacker_BreakDamageExtraAddedRatio");
                    tgt_res_mod = tdget("Defender_AllDamageTypeResistance");
                    let def_red = tdget("Defender_AllDamageReduce");
                    if def_red > 0.0 {
                        red_mult *= (1.0 - def_red).max(0.0);
                    }
                    if tdd
                        .get("AttackData_ConstFinalDamage")
                        .is_some_and(|&v| v <= 0.0)
                    {
                        red_mult = 0.0;
                    }
                }
                for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        if m.stats_detached {
                            continue;
                        }
                        if did_normal_break_this_hit
                            && is_red_stance_break
                            && m.spawn_order >= break_loop_start_order
                        {
                            continue;
                        }
                        if let Some(&m_red) = m.properties.get("AllDamageReduce") {
                            if m_red > 0.0 {
                                red_mult *= (1.0 - m_red).max(0.0);
                            }
                        }
                        tgt_res_mod += m
                            .properties
                            .get("AllDamageTypeResistance")
                            .copied()
                            .unwrap_or(0.0);
                        vuln += m
                            .properties
                            .get("BreakDamageTakenRatio")
                            .copied()
                            .unwrap_or(0.0);
                    }
                }
                res_pen += -tgt_res_mod;
            }

            let dr = (1.0 - red_mult).clamp(0.0, 1.0);
            let def_mult = (atk_lvl as f64 + 20.0)
                / ((tgt_lvl as f64 + 20.0) * (1.0 - def_shred - def_ignore).max(0.0)
                    + (atk_lvl as f64 + 20.0));
            let res_mult = 1.0 - (base_res - res_pen);
            let vuln_mult = 1.0 + vuln;
            let tough_red_mult = if was_already_broken {
                1.0
            } else {
                (1.0 - base_tdr).max(0.0)
            };
            let break_dmg = base_break
                * elem_mult
                * tough_mult
                * (1.0 + be)
                * (1.0 + extra_break_boost.max(-0.99))
                * def_mult
                * res_mult
                * vuln_mult
                * tough_red_mult
                * (1.0 - dr)
                * vm_base_multi;
            total_break_dmg += break_dmg;
            if self.record_break_damage && break_dmg > 0.0 {
                let bd = DamageBreakdown {
                    base_dmg: base_break * elem_mult * tough_mult,
                    crit_mult: 1.0,
                    is_crit: false,
                    dmg_boost_mult: (1.0 + be) * (1.0 + extra_break_boost.max(-0.99)),
                    def_mult,
                    res_mult,
                    vuln_mult,
                    reduction_mult: tough_red_mult,
                    barrier_mult: 1.0 - dr,
                    fatigue_mult: 1.0,
                    final_damage: break_dmg,
                    dmg_boost: be,
                    def_shred: def_shred + def_ignore,
                    eff_res: base_res - res_pen,
                    elation_point_num: 0.0,
                    punchline_mult: 1.0,
                };
                self.damage_log.push(DamageEventRecord {
                    av: self.current_av,
                    attacker_id: attacker_id.to_string(),
                    target_id: tid.to_string(),
                    ability_name: "WeaknessBreak".to_string(),
                    element: elem.to_string(),
                    skill_type: "Break".to_string(),
                    attack_type: "Break".to_string(),
                    toughness_damage: 0.0,
                    is_dot: false,
                    breakdown: bd,
                });
            }

            // Apply break HP loss (matching effects.py:670-704)
            let mut break_killed = false;
            let mut real_break_loss = 0.0;
            let is_inf = self
                .get_entity(tid)
                .is_some_and(|e| e.is_infinite_hp || e.vm_phase_change_pending);
            if !is_inf && break_dmg > 0.0 {
                let (_shd_abs, break_rem) = self.absorb_entity_shield(tid, break_dmg, true)?;
                let mut break_limbo_triggered = false;
                let mut break_lock_hp_reached = false;
                if break_rem > 0.0 {
                    if self.hp_shared_groups.contains_key(tid) {
                        real_break_loss =
                            self.propagate_hp_shared_group(tid, break_rem, attacker_id)?;
                    } else {
                        let mut break_should_fire_mortal = false;
                        let mut phase_floor = 0.0;
                        let mut rem = break_rem;
                        if let Some(te) = self.get_entity_mut(tid) {
                            let locked_floor = te.min_locked_hp_floor();
                            let old_hp = te.current_hp;
                            if locked_floor > 0.0
                                && old_hp >= locked_floor - 1e-6
                                && old_hp - rem < locked_floor - 1e-6
                            {
                                break_lock_hp_reached = true;
                                rem = (old_hp - locked_floor).max(0.0);
                            }
                            if te.is_enemy && rem > 0.0 && old_hp > 0.0 && old_hp - rem <= 0.0 {
                                if te.monster_phase.max(1) < te.max_phase.max(1) {
                                    phase_floor = 1.0;
                                    te.vm_limbo_pending = true;
                                    break_limbo_triggered = true;
                                } else {
                                    break_should_fire_mortal = true;
                                }
                            }
                        }
                        if break_should_fire_mortal {
                            let mut mortal_ctx = ExecutionContext::new(tid, "");
                            mortal_ctx.param_entity_id = Some(tid.to_string());
                            mortal_ctx.change_value = rem;
                            mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                            self.dispatch_event("OnBeforeMortallyWonded", Some(tid), &mut mortal_ctx)?;
                        }
                        if let Some(te) = self.get_entity_mut(tid) {
                            let was_strictly_alive = te.current_hp > 0.0;
                            let locked_floor = te.min_locked_hp_floor();
                            let hp_floor = locked_floor.max(phase_floor);
                            let old_hp = te.current_hp;
                            if locked_floor > 0.0
                                && old_hp >= locked_floor - 1e-6
                                && old_hp - rem < locked_floor - 1e-6
                            {
                                break_lock_hp_reached = true;
                            }
                            te.current_hp = (old_hp - rem).max(hp_floor);
                            real_break_loss = (old_hp - te.current_hp).max(0.0);
                            if was_strictly_alive && te.current_hp <= 0.0 {
                                break_killed = true;
                            }
                        }
                    }
                    if !self.hp_shared_groups.contains_key(tid) {
                        self.sync_hp_shared_subtargets(tid);
                    }
                }
                if break_lock_hp_reached {
                    let mut lock_ctx = ExecutionContext::new(tid, "");
                    lock_ctx.param_entity_id = Some(tid.to_string());
                    self.dispatch_event("OnLockHPThresholdReached", Some(tid), &mut lock_ctx)?;
                }
                if real_break_loss > 0.0 {
                    self.emit_hp_change(tid, -real_break_loss, Some(attacker_id), "ElementDamage", true)?;
                }
                if break_killed {
                    if self.modifier_engine.has_behavior_flag(tid, "Deathrattle", None) {
                        if let Some(te) = self.get_entity_mut(tid) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
                        self.pending_dying_entities.push((tid.to_string(), attacker_id.to_string()));
                    }
                }
                if break_limbo_triggered {
                    self.trigger_or_defer_limbo(tid, attacker_id)?;
                }
            }

            // Dispatch OnBeingBreak / OnRedStanceBeingBreak & OnListenBreak + elemental debuff (skipped on sub-stance bar depletion)
            if !is_sub_stance {
            let mut brk_ev_ctx = ExecutionContext::new(tid, ability_name);
            brk_ev_ctx.param_entity_id = Some(attacker_id.to_string());
            if is_red_stance_break {
                self.dispatch_event("OnRedStanceBeingBreak", Some(tid), &mut brk_ev_ctx)?;
            } else {
                self.dispatch_event("OnBeingBreak", Some(tid), &mut brk_ev_ctx)?;
            }
            let mut lb_ctx = ExecutionContext::new(tid, ability_name);
            lb_ctx.param_entity_id = Some(tid.to_string());
            lb_ctx.param_entity2_id = Some(attacker_id.to_string());
            self.dispatch_event("OnListenBreak", None, &mut lb_ctx)?;

            // Apply elemental break debuff modifier (matching executor.py:282-350)
            let mod_name_opt = match elem {
                "Physical" => Some("MCommon_Element_Bleed"),
                "Fire" => Some("MCommon_Element_Burn"),
                "Ice" => Some("MCommon_Element_Frozen"),
                "Lightning" | "Thunder" => Some("MCommon_Element_Electric"),
                "Wind" => Some("MCommon_Element_Poison"),
                "Quantum" => Some("MCommon_Element_Entangle"),
                "Imaginary" => Some("MCommon_Element_Confine"),
                _ => None,
            };
            if let Some(mod_name) = mod_name_opt {
                let mut entangle_ok = true;
                if elem == "Quantum" {
                    let ctrl_immune = self.modifier_engine.has_behavior_flag(tid, "Endurance", None)
                        || self.modifier_engine.has_behavior_flag(tid, "EnduranceLogicOnly", None)
                        || self.get_entity(tid).is_some_and(|e| {
                            e.debuff_resist.get("STAT_CTRL").copied().unwrap_or(0.0) >= 1.0 - 1e-6
                        });
                    if ctrl_immune {
                        entangle_ok = false;
                    } else if self.v2_modifier_oracle_enabled {
                        entangle_ok = self.check_v2_modifier_oracle(attacker_id, tid, mod_name);
                    }
                }
                if entangle_ok {
                    let mut dyn_map: FxHashMap<i32, f64> = FxHashMap::default();
                    let mut init_count: Option<i32> = None;
                    let init_life: f64;
                    match elem {
                        "Quantum" => {
                            init_life = 1.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 0.6);
                            dyn_map.insert(dotnet_hash("MDF_BeingHitDamageValue"), 0.0);
                            dyn_map.insert(dotnet_hash("MDF_ActionDelayRatio"), 0.20);
                            dyn_map.insert(560166466, 1.0);
                            dyn_map.insert(808921108, 5.0);
                            dyn_map.insert(dotnet_hash("Max_Count"), 5.0);
                        }
                        "Wind" => {
                            init_life = 2.0;
                            init_count = Some(if tgt_is_boss { 3 } else { 1 });
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 1.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Fire" => {
                            init_life = 2.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 1.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Lightning" | "Thunder" => {
                            init_life = 2.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 2.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Ice" => {
                            init_life = 1.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 1.0);
                        }
                        "Physical" => {
                            init_life = 2.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 2.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Imaginary" => {
                            init_life = 1.0;
                            dyn_map.insert(dotnet_hash("MDF_ActionDelayRatio"), 0.30);
                            dyn_map.insert(-811945046, 0.10);
                        }
                        _ => {
                            init_life = 2.0;
                        }
                    }
                    let brk_mod_ctx = ExecutionContext::new(attacker_id, "");
                    self.add_modifier_with_lifecycle(
                        tid,
                        mod_name,
                        "",
                        Some(init_life),
                        init_count,
                        None,
                        false,
                        None,
                        false,
                        dyn_map,
                        FxHashMap::default(),
                        &brk_mod_ctx,
                    )?;
                }
            }
            }

            // Dispatch OnTriggerBreak on breaker
            let mut tb_ctx = ExecutionContext::new(attacker_id, ability_name);
            tb_ctx.param_entity_id = Some(tid.to_string());
            self.dispatch_event("OnTriggerBreak", Some(attacker_id), &mut tb_ctx)?;

            if break_killed {
                break;
            }
            if is_sub_stance {
                if rem_amount > 1e-9 {
                    continue;
                }
                break;
            }
            if !is_red_stance_break {
                did_normal_break_this_hit = true;
            }
            let enter_red = !is_red_stance_break
                && self.get_entity(tid).is_some_and(|e| {
                    e.current_hp > 0.0 && e.max_red_stance > 0.0 && e.red_stance_count > 0
                });
            if enter_red {
                if let Some(te) = self.get_entity_mut(tid) {
                    te.red_stance_active = true;
                    te.current_red_stance = te.max_red_stance;
                }
                let mut ers_ctx = ExecutionContext::new(tid, ability_name);
                ers_ctx.param_entity_id = Some(attacker_id.to_string());
                self.dispatch_event("OnEnterRedStance", Some(tid), &mut ers_ctx)?;
                if overflow > 1e-9 {
                    rem_amount = overflow;
                    continue;
                }
                if rem_amount > 1e-9 {
                    continue;
                }
            }
            break;
        }

        Ok(total_break_dmg)
    }

    fn exec_summon_monster(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        const MAX_ENEMY_SLOTS: usize = 5;
        let Some(Value::Array(data_list)) = map.get("SummonMonsterDataList") else {
            return Ok(());
        };
        let delay_ratio_override = map.get("DelayRatio");
        let caster_id = ctx.caster_id.clone();
        let mut spawned_entries: Vec<(String, SummonMonsterBlueprint)> = Vec::new();

        if self.is_infinite_wave
            && data_list
                .first()
                .and_then(Value::as_object)
                .and_then(|em| em.get("LocationType"))
                .and_then(Value::as_str)
                == Some("FormationRecord")
        {
            let em = data_list[0].as_object().unwrap();
            let limit = self.infinite_wave_pool.len().min(self.infinite_wave_max_count);
            if self.infinite_wave_cursor < limit {
                let (bp, _eg) = self.infinite_wave_pool[self.infinite_wave_cursor].clone();
                self.infinite_wave_cursor += 1;
                let summon_name = self.alloc_infinite_enemy_name(&bp.name);
                let slot_val = em
                    .get("MonsterSlot")
                    .map(|s| self.eval_dynamic_value(Some(s), ctx, -1.0).round() as i32)
                    .unwrap_or(-1);
                let init_dist = if let Some(dr_spec) = delay_ratio_override {
                    let dr = self.eval_dynamic_value(Some(dr_spec), ctx, 0.3);
                    (10000.0 * dr).max(0.0)
                } else {
                    bp.initial_distance
                };
                let eid = EntityId(self.next_summon_eid);
                self.next_summon_eid += 1;
                let mut ent = Entity::new(eid, summon_name.clone(), bp.base_speed, bp.max_hp, true);
                ent.base_atk = bp.base_atk;
                ent.base_def = bp.base_def;
                ent.base_effect_res = bp.effect_res;
                ent.level = bp.level;
                ent.max_toughness = bp.max_toughness;
                ent.current_toughness = bp.max_toughness;
                ent.max_stance_count = bp.stance_count.max(1);
                ent.current_stance_count = bp.stance_count.max(1);
                ent.distance_remaining = init_dist;
                ent.is_boss = bp.is_boss;
                ent.weaknesses = bp.weaknesses.clone();
                ent.damage_res = bp.damage_res.clone();
                ent.monster_id = bp.monster_id;
                ent.monster_template_id = bp.monster_template_id;
                ent.monster_rank = bp.rank.clone();
                ent.custom_value_tag_hashes = bp.custom_value_tag_hashes.clone();

                let max_field = self.infinite_wave_max_field.max(1);
                let target_slot: usize = if slot_val >= 0 {
                    slot_val as usize
                } else {
                    let mut occupied = FxHashSet::default();
                    let mut fallback_idx = 0usize;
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
                        if e.current_hp > 0.0 || e.in_deathrattle_limbo {
                            let s = e.infinite_formation_slot.unwrap_or(fallback_idx);
                            occupied.insert(s);
                        }
                        fallback_idx += 1;
                    }
                    (0..max_field)
                        .find(|s| !occupied.contains(s))
                        .unwrap_or(max_field)
                };
                ent.infinite_formation_slot = Some(target_slot);
                self.infinite_spawn_diag.push((
                    self.current_av,
                    summon_name.clone(),
                    target_slot,
                    self.recorded_formation_slots.clone(),
                ));

                let mut replace_idx: Option<(usize, String)> = None;
                let mut fallback_idx = 0usize;
                for (idx, e) in self.entities.iter().enumerate() {
                    if !e.is_enemy
                        || e.is_stage_controller
                        || e.is_battle_event
                        || e.is_countdown
                        || e.not_in_formation
                        || self.removed_from_formation.contains(&e.name)
                    {
                        continue;
                    }
                    let cur_slot = e.infinite_formation_slot.unwrap_or(fallback_idx);
                    fallback_idx += 1;
                    if e.current_hp <= 0.0 && !e.in_deathrattle_limbo && cur_slot == target_slot {
                        replace_idx = Some((idx, e.name.clone()));
                        break;
                    }
                }

                let insert_idx = if let Some((idx, dead_name)) = replace_idx {
                    self.removed_from_formation.insert(dead_name);
                    idx
                } else {
                    let mut chosen: Option<usize> = None;
                    let mut last_in_fmt_idx: Option<usize> = None;
                    let mut fb = 0usize;
                    for (idx, e) in self.entities.iter().enumerate() {
                        if !e.is_enemy
                            || e.is_stage_controller
                            || e.is_battle_event
                            || e.is_countdown
                            || e.not_in_formation
                            || self.removed_from_formation.contains(&e.name)
                        {
                            continue;
                        }
                        last_in_fmt_idx = Some(idx);
                        let cur_slot = e.infinite_formation_slot.unwrap_or(fb);
                        fb += 1;
                        if cur_slot > target_slot {
                            chosen = Some(idx);
                            break;
                        }
                    }
                    chosen
                        .or_else(|| last_in_fmt_idx.map(|i| i + 1))
                        .unwrap_or(self.entities.len())
                };
                self.next_spawn_seq += 1;
                let seq = self.next_spawn_seq;
                self.entities.insert(insert_idx, ent);
                self.entities[insert_idx].spawn_seq = seq;
                for (&dk, &dv) in &bp.initial_dynamics {
                    self.entity_dynamics.insert((summon_name.clone(), dk), dv);
                }
                self.newly_summoned_enemies
                    .push((summon_name.clone(), bp.ai_spec_json.clone()));
                spawned_entries.push((summon_name, bp));
            }
        } else {
        for entry in data_list {
            let Some(em) = entry.as_object() else {
                continue;
            };
            let in_formation_count = self
                .entities
                .iter()
                .filter(|e| {
                    e.is_enemy
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                        && !e.is_stage_controller
                        && !e.is_battle_event
                        && !e.is_countdown
                        && !e.not_in_formation
                        && !self.removed_from_formation.contains(&e.name)
                })
                .count();
            if in_formation_count >= MAX_ENEMY_SLOTS {
                break;
            }

            let mut mid = self
                .eval_dynamic_value(em.get("MonsterID"), ctx, 0.0)
                .round_ties_even() as i32;
            if mid <= 0 {
                if let Some(cv) = em.get("MonsterIDFromCustomValue") {
                    if let Some(h) = parse_hash_from_value(cv) {
                        let v = self.resolve_hash_value(h, ctx);
                        if v > 0.0 {
                            mid = v.round_ties_even() as i32;
                        }
                    }
                }
            }
            let explicit_mid = mid > 0;
            if mid <= 0 && !self.summon_blueprints.is_empty() {
                // Match Python stage_runner.py:721-722 fallback when MonsterID hash (e.g. SummonID01) is unset:
                // prefer v2_enemy_spawns near current_av if available, else first deterministic wave summon blueprint.
                let cur_av = self.current_av;
                for (idx, (sp_av, sp_id, _sp_name)) in self.v2_enemy_spawns.iter().enumerate() {
                    if self.used_v2_spawn_indices.contains(&idx) {
                        continue;
                    }
                    if (*sp_av - cur_av).abs() <= 0.15 {
                        if self.summon_blueprints.contains_key(sp_id) {
                            mid = *sp_id;
                            self.used_v2_spawn_indices.insert(idx);
                            break;
                        }
                        let sp_str = sp_id.to_string();
                        if let Some((&cid, _)) = self.summon_blueprints.iter().find(|(&cid, bp)| {
                            bp.monster_template_id == *sp_id || cid.to_string().starts_with(&sp_str)
                        }) {
                            mid = cid;
                            self.used_v2_spawn_indices.insert(idx);
                            break;
                        }
                    }
                }
                if mid <= 0 {
                    if let Some(&first_mid) = self.summon_blueprints.keys().min() {
                        mid = first_mid;
                    }
                }
            }
            if mid <= 0 {
                if self.diag_trace_enabled {
                    self.delay_diag.push((
                        self.current_av,
                        caster_id.clone(),
                        0.0,
                        0.0,
                        format!("summon_skip_mid0(ab={})", ctx.ability_name),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        self.summon_blueprints.keys().map(|k| k.to_string()).collect(),
                    ));
                }
                continue;
            }
            if !self.v2_enemy_spawns.is_empty()
                && self.infinite_wave_pool.is_empty()
                && self.summon_blueprints.len() > 1
                && (!explicit_mid || self.summon_blueprints.contains_key(&mid))
            {
                let cur_av = self.current_av;
                let mut picked_mid: Option<i32> = None;
                let mut picked_idx: Option<usize> = None;
                for (idx, (sp_av, sp_id, _sp_name)) in self.v2_enemy_spawns.iter().enumerate() {
                    if self.used_v2_spawn_indices.contains(&idx) {
                        continue;
                    }
                    if (*sp_av - cur_av).abs() <= 0.15 {
                        if self.summon_blueprints.contains_key(sp_id) {
                            picked_mid = Some(*sp_id);
                            picked_idx = Some(idx);
                            break;
                        }
                        let sp_str = sp_id.to_string();
                        if let Some((&cid, _)) = self.summon_blueprints.iter().find(|(&cid, bp)| {
                            bp.monster_template_id == *sp_id || cid.to_string().starts_with(&sp_str)
                        }) {
                            picked_mid = Some(cid);
                            picked_idx = Some(idx);
                            break;
                        }
                    }
                }
                if let (Some(pm), Some(pidx)) = (picked_mid, picked_idx) {
                    self.used_v2_spawn_indices.insert(pidx);
                    mid = pm;
                }
            }

            let bp_opt = self
                .summon_blueprints
                .get(&mid)
                .or_else(|| {
                    self.summon_blueprints
                        .values()
                        .find(|b| b.monster_template_id == mid)
                })
                .cloned();
            let Some(bp) = bp_opt else {
                if self.diag_trace_enabled {
                    self.delay_diag.push((
                        self.current_av,
                        caster_id.clone(),
                        0.0,
                        0.0,
                        format!("summon_no_bp(mid={mid})"),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        self.summon_blueprints.keys().map(|k| k.to_string()).collect(),
                    ));
                }
                continue;
            };

            let caster_seq = {
                let c = self
                    .summon_seq_by_caster
                    .entry(caster_id.clone())
                    .or_insert(0);
                *c += 1;
                *c
            };
            let mut summon_name = {
                let s = self
                    .summon_seq_by_name
                    .entry(bp.name.clone())
                    .or_insert(0);
                *s += 1;
                format!("{}_{}", bp.name, *s)
            };
            while self.entities.iter().any(|e| e.name == summon_name) {
                let s = self
                    .summon_seq_by_name
                    .entry(bp.name.clone())
                    .or_insert(0);
                *s += 1;
                summon_name = format!("{}_{}", bp.name, *s);
            }

            let init_dist = if let Some(dr_spec) = delay_ratio_override {
                let dr = self.eval_dynamic_value(Some(dr_spec), ctx, bp.initial_delay_ratio);
                (10000.0 * dr).max(0.0)
            } else {
                bp.initial_distance
            };

            let eid = EntityId(self.next_summon_eid);
            self.next_summon_eid += 1;
            let mut ent = Entity::new(eid, summon_name.clone(), bp.base_speed, bp.max_hp, true);
            ent.base_atk = bp.base_atk;
            ent.base_def = bp.base_def;
            ent.base_effect_res = bp.effect_res;
            ent.level = bp.level;
            ent.max_toughness = bp.max_toughness;
            ent.current_toughness = bp.max_toughness;
            ent.max_stance_count = bp.stance_count.max(1);
            ent.current_stance_count = bp.stance_count.max(1);
            ent.distance_remaining = init_dist;
            ent.is_boss = bp.is_boss;
            ent.weaknesses = bp.weaknesses.clone();
            ent.damage_res = bp.damage_res.clone();
            ent.monster_id = bp.monster_id;
            ent.monster_template_id = bp.monster_template_id;
            ent.monster_rank = bp.rank.clone();
            ent.master_name = Some(caster_id.clone());
            ent.custom_value_tag_hashes = bp.custom_value_tag_hashes.clone();
            ent.max_phase = bp.max_phase.max(bp.phase_max_hps.len() as i32).max(1);
            ent.phase_max_hps = bp.phase_max_hps.clone();
            ent.phase_max_toughnesses = bp.phase_max_toughnesses.clone();

            let loc_type = em
                .get("LocationType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let caster_idx = self
                .entities
                .iter()
                .position(|e| {
                    e.name == caster_id
                        && e.is_enemy
                        && !e.is_battle_event
                        && !e.is_countdown
                })
                .or_else(|| {
                    self.entities.iter().position(|e| {
                        e.is_enemy
                            && e.is_boss
                            && e.current_hp > 0.0
                            && !e.is_battle_event
                            && !e.is_countdown
                    })
                })
                .or_else(|| {
                    self.entities.iter().position(|e| {
                        e.is_enemy
                            && e.current_hp > 0.0
                            && !e.is_battle_event
                            && !e.is_countdown
                    })
                })
                .unwrap_or(self.entities.len());
            let first_enemy_idx = self
                .entities
                .iter()
                .position(|e| e.is_enemy && !e.is_battle_event && !e.is_countdown)
                .unwrap_or(self.entities.len());

            let insert_idx = match loc_type {
                "KeepOnEdge" => {
                    if caster_seq % 2 == 0 {
                        caster_idx
                    } else {
                        (caster_idx + 1).min(self.entities.len())
                    }
                }
                "AroundCaster" => match (caster_seq - 1) % 3 + 1 {
                    1 => first_enemy_idx,
                    2 => (caster_idx + 1).min(self.entities.len()),
                    _ => caster_idx,
                },
                "BeforeCaster" => caster_idx,
                "AfterCaster" => (caster_idx + 1).min(self.entities.len()),
                "First" | "KeepOnFirst" => first_enemy_idx,
                "Last" | "KeepOnLast" => self.entities.len(),
                _ => self.entities.len(),
            };
            self.next_spawn_seq += 1;
            let seq = self.next_spawn_seq;
            self.entities.insert(insert_idx, ent);
            self.entities[insert_idx].spawn_seq = seq;
            for (&dk, &dv) in &bp.initial_dynamics {
                self.entity_dynamics.insert((summon_name.clone(), dk), dv);
            }
            self.newly_summoned_enemies
                .push((summon_name.clone(), bp.ai_spec_json.clone()));
            spawned_entries.push((summon_name, bp));
        }
        }

        if !spawned_entries.is_empty() {
            self.sync_views();
            let spawned_names: Vec<String> = spawned_entries.iter().map(|(n, _)| n.clone()).collect();
            self.named_targets_map
                .insert("LastSummonMonsters".to_string(), spawned_names);
            for (sname, bp) in spawned_entries {
                self.init_spawned_monster(&sname, &bp)?;
            }
            self.sync_views();
        }
        Ok(())
    }

    /// Initialize a newly spawned monster (OnListenCharacterCreate, halos, MaxHP sync,
    /// AbilityList OnAdd, PassiveSkillInitiate / passive_start_abilities OnStart,
    /// and Monster_Common_PassiveSkill_StanceBreak_Action).
    pub fn init_spawned_monster(
        &mut self,
        sname: &str,
        bp: &SummonMonsterBlueprint,
    ) -> Result<(), String> {
        let mut create_ctx = ExecutionContext::new(sname, "");
        create_ctx.param_entity_id = Some(sname.to_string());
        self.dispatch_event("OnListenCharacterCreate", None, &mut create_ctx)?;
        self.attach_halos_to_new_entity(sname)?;

        // Align full HP to buffed MaxHP after OnListenCharacterCreate and halos
        let new_max_hp = self.calculate_entity_stat(sname, StatType::MaxHpPercent, false, None);
        if let Some(e) = self.get_entity_mut(sname) {
            if new_max_hp > e.current_hp {
                e.current_hp = new_max_hp;
            }
        }

        // Pass 1: AbilityList OnAdd (skipping Camera/BGM/MuteHitFly/StanceBreak_Action)
        let mut has_stance_break_action = false;
        let mut triggered: FxHashSet<String> = FxHashSet::default();
        for ab_name in &bp.ability_list {
            if ab_name.contains("StanceBreak_Action") {
                has_stance_break_action = true;
            }
            if ab_name.is_empty()
                || ab_name.ends_with("_Camera")
                || ab_name.contains("_Camera_")
                || ab_name.contains("BGM")
                || ab_name.contains("MuteHitFly")
                || ab_name.contains("StanceBreak_Action")
            {
                continue;
            }
            if self.bundle.abilities.contains_key(ab_name) {
                let mut sub = ExecutionContext::new(sname, ab_name);
                sub.ability_target_ids = vec![sname.to_string()];
                sub.modifier_owner_id = Some(sname.to_string());
                self.execute_ability(ab_name, sub, "OnAdd")?;
            }
        }

        // Pass 2: PassiveSkillInitiate & Passive SkillList EntryAbility OnStart
        for ab_name in &bp.ability_list {
            if ab_name.contains("PassiveSkillInitiate")
                && !triggered.contains(ab_name)
                && self.bundle.abilities.contains_key(ab_name)
            {
                triggered.insert(ab_name.clone());
                let mut sub = ExecutionContext::new(sname, ab_name);
                sub.ability_target_ids = vec![sname.to_string()];
                sub.modifier_owner_id = Some(sname.to_string());
                self.execute_ability(ab_name, sub, "OnStart")?;
            }
        }
        for ab_name in &bp.passive_start_abilities {
            if ab_name.contains("StanceBreak_Action") {
                has_stance_break_action = true;
                continue;
            }
            if ab_name.is_empty()
                || ab_name.contains("BGM")
                || ab_name.contains("MuteHitFly")
                || triggered.contains(ab_name)
            {
                continue;
            }
            if self.bundle.abilities.contains_key(ab_name) {
                triggered.insert(ab_name.clone());
                let mut sub = ExecutionContext::new(sname, ab_name);
                sub.ability_target_ids = vec![sname.to_string()];
                sub.modifier_owner_id = Some(sname.to_string());
                self.execute_ability(ab_name, sub, "OnStart")?;
            }
        }
        if has_stance_break_action
            && self
                .bundle
                .abilities
                .contains_key("Monster_Common_PassiveSkill_StanceBreak_Action")
        {
            let mut st_ctx = ExecutionContext::new(
                sname,
                "Monster_Common_PassiveSkill_StanceBreak_Action",
            );
            st_ctx.ability_target_ids = vec![sname.to_string()];
            st_ctx.modifier_owner_id = Some(sname.to_string());
            self.add_modifier_with_lifecycle(
                sname,
                "Local_ListenRedStance",
                "",
                None,
                None,
                None,
                false,
                None,
                false,
                FxHashMap::default(),
                FxHashMap::default(),
                &st_ctx,
            )?;
        }
        Ok(())
    }

    fn exec_create_battle_event(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let event_id = self
            .eval_dynamic_value(map.get("EventID"), ctx, 0.0)
            .round_ties_even() as i32;
        if event_id <= 0 {
            return Ok(());
        }
        let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                init_dyn.insert(dh, self.eval_dynamic_value(Some(dv), ctx, 0.0));
            }
        }

        let be_name = format!("BattleEvent_{event_id}");
        let Some(bp) = self.battle_event_blueprints.get(&event_id).cloned() else {
            self.active_battle_event_ids.insert(event_id);
            return Ok(());
        };

        let robin_spd = init_dyn
            .get(&dotnet_hash("BattleEvent_RobinS_00_BaseSpeed"))
            .copied()
            .unwrap_or(0.0);
        let dv_be_spd = init_dyn
            .get(&dotnet_hash("DV_BE_BaseSpeed"))
            .copied()
            .unwrap_or(0.0);
        let top_spd = self.eval_dynamic_value(map.get("OverrideSpeed"), ctx, 0.0);
        let init_ov_spd = if top_spd > 0.0 { top_spd } else { 0.0 };
        let spd = if top_spd > 0.0 {
            top_spd
        } else if robin_spd > 0.0 {
            robin_spd
        } else if dv_be_spd > 0.0 {
            dv_be_spd
        } else {
            bp.base_speed
        }
        .max(1.0);

        let team_str = map
            .get("Team")
            .and_then(Value::as_str)
            .unwrap_or(&bp.team);
        let is_enemy_team = team_str == "TeamDark";
        let prop_from = if map.contains_key("PropertyFromTarget") {
            resolve_target_type(self, map.get("PropertyFromTarget"), ctx)
        } else {
            Vec::new()
        };
        let eff_level = if prop_from.as_slice() == ["__LEVEL__"] {
            0
        } else {
            bp.level
        };
        let is_dummy = bp.event_sub_type == "DummyCharacter";
        let init_dist = if bp.have_action_delay { 10000.0 } else { 1e12 };

        if let Some(ent) = self.get_entity_mut(&be_name) {
            ent.level = eff_level;
            ent.is_enemy = is_enemy_team;
            ent.base_speed = spd;
            ent.initial_override_base_speed = init_ov_spd;
            ent.base_atk = bp.base_atk;
            ent.base_max_hp = bp.max_hp;
            ent.current_hp = bp.max_hp;
            ent.max_energy = bp.max_sp;
            ent.element = bp.element.clone();
            ent.have_action_delay = bp.have_action_delay;
            ent.distance_remaining = init_dist;
            ent.master_name = Some(ctx.caster_id.clone());
            ent.is_battle_event = true;
            ent.is_countdown = true;
            ent.battle_event_sub_type = bp.event_sub_type.clone();
            ent.is_dummy = is_dummy;
            ent.removed_from_battle = false;
        } else {
            let eid = EntityId(self.next_summon_eid);
            self.next_summon_eid += 1;
            let mut ent = Entity::new(eid, be_name.clone(), spd, bp.max_hp, is_enemy_team);
            ent.avatar_id = event_id as u32;
            ent.level = eff_level;
            ent.initial_override_base_speed = init_ov_spd;
            ent.base_atk = bp.base_atk;
            ent.base_crit_rate = 0.0;
            ent.base_crit_dmg = 0.5;
            ent.max_energy = bp.max_sp;
            ent.element = bp.element.clone();
            ent.have_action_delay = bp.have_action_delay;
            ent.distance_remaining = init_dist;
            ent.master_name = Some(ctx.caster_id.clone());
            ent.is_battle_event = true;
            ent.is_countdown = true;
            ent.battle_event_sub_type = bp.event_sub_type.clone();
            ent.is_dummy = is_dummy;
            self.next_spawn_seq += 1;
            ent.spawn_seq = self.next_spawn_seq;
            self.entities.push(ent);
        }

        for (&dk, &dv) in &bp.initial_dynamics {
            self.entity_dynamics.insert((be_name.clone(), dk), dv);
        }
        for (&dk, &dv) in &init_dyn {
            self.entity_dynamics.insert((be_name.clone(), dk), dv);
        }
        self.active_battle_event_ids.insert(event_id);
        if !bp.skills.is_empty() {
            self.battle_event_skills
                .insert(be_name.clone(), bp.skills.clone());
            self.battle_event_default_skill
                .insert(be_name.clone(), bp.default_skill_key.clone());
        }
        if !bp.elation_skills.is_empty() {
            self.entity_elation_skills
                .insert(be_name.clone(), bp.elation_skills.clone());
        }
        if !bp.skill_list.is_empty() {
            self.entity_skill_lists
                .insert(be_name.clone(), bp.skill_list.clone());
        }
        if !bp.skill_tags.is_empty() {
            if let Some(ent) = self.get_entity_mut(&be_name) {
                for (sk_k, tags) in &bp.skill_tags {
                    let entry = ent.skill_tags.entry(sk_k.clone()).or_default();
                    for &tg in tags {
                        if !entry.contains(&tg) {
                            entry.push(tg);
                        }
                    }
                }
            }
        }
        self.named_targets_map
            .insert("BattleEventCaster".to_string(), vec![ctx.caster_id.clone()]);
        let be_list = self
            .named_targets_map
            .entry("BattleEventEntityList".to_string())
            .or_default();
        if !be_list.contains(&be_name) {
            be_list.push(be_name.clone());
        }
        self.sync_views();

        let mut triggered: FxHashSet<String> = FxHashSet::default();
        for ab_name in bp.passive_start_abilities.iter().chain(bp.ability_list.iter()) {
            if ab_name.is_empty()
                || !triggered.insert(ab_name.clone())
                || !self.bundle.abilities.contains_key(ab_name)
            {
                continue;
            }
            let mut sub = ExecutionContext::new(&be_name, ab_name);
            sub.ability_target_ids = vec![be_name.clone()];
            sub.modifier_owner_id = Some(be_name.clone());
            self.execute_ability(ab_name, sub, "OnStart")?;
        }
        if let Some(Value::Array(on_create)) = map.get("OnBattleEventCreate") {
            if !on_create.is_empty() {
                let mut create_ctx = ctx.clone_with_param(Some(be_name.clone()));
                self.execute_tasks(on_create, &mut create_ctx)?;
            }
        }
        let mut listen_ctx = ExecutionContext::new(&ctx.caster_id, "");
        listen_ctx.param_entity_id = Some(be_name);
        self.dispatch_event("OnListenBattleEventCreate", None, &mut listen_ctx)?;
        self.sync_views();
        Ok(())
    }

    fn exec_create_servant(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let sv_id = self
            .eval_dynamic_value(map.get("ServantID"), ctx, 0.0)
            .round_ties_even() as i32;
        if sv_id <= 0 {
            return Ok(());
        }
        let already_alive = self.entities.iter().any(|e| {
            e.is_memosprite
                && e.master_name.as_deref() == Some(ctx.caster_id.as_str())
                && e.current_hp > 0.0
        });
        if already_alive {
            return Ok(());
        }
        let Some(bp) = self.servant_blueprints.get(&sv_id).cloned() else {
            return Ok(());
        };
        let Some(master) = self.get_entity(&ctx.caster_id).cloned() else {
            return Ok(());
        };

        let master_white_hp = if master.base_white_hp > 0.0 {
            master.base_white_hp
        } else {
            master.base_max_hp
        };
        let sv_max_hp = master.base_max_hp * bp.hp_inherit + bp.hp_base;
        let sv_white_hp = master_white_hp * bp.hp_inherit;
        let sv_speed = master.base_speed * bp.speed_inherit + bp.speed_base;
        let sv_white_speed = master.base_white_speed * bp.speed_inherit + bp.speed_base;
        let eff_speed = if sv_speed > 0.0 { sv_speed.max(1.0) } else { 1.0 };
        let init_dist = if sv_speed <= 0.0 { 1e12 } else { 10000.0 };

        if let Some(pos) = self.entities.iter().position(|e| e.name == bp.name) {
            let was_dead = self.entities[pos].current_hp <= 0.0;
            let mut ent = if was_dead {
                self.entities.remove(pos)
            } else {
                std::mem::replace(&mut self.entities[pos], Entity::new(EntityId(0), String::new(), 1.0, 1.0, false))
            };
            ent.avatar_id = sv_id as u32;
            ent.level = master.level;
            ent.element = master.element.clone();
            ent.path = master.path.clone();
            ent.eidolon = master.eidolon;
            ent.is_enemy = false;
            ent.is_memosprite = true;
            ent.is_player_controlled = bp.is_player_controlled;
            ent.master_name = Some(ctx.caster_id.clone());
            ent.have_action_delay = sv_speed > 0.0;
            ent.base_speed = eff_speed;
            ent.base_white_speed = sv_white_speed;
            ent.base_max_hp = sv_max_hp;
            ent.base_white_hp = sv_white_hp;
            ent.current_hp = sv_max_hp;
            ent.shield = 0.0;
            ent.max_energy = 0.0;
            ent.energy = 0.0;
            ent.distance_remaining = init_dist;
            ent.base_atk = master.base_atk;
            ent.base_white_atk = master.base_white_atk;
            ent.base_def = master.base_def;
            ent.base_white_def = master.base_white_def;
            ent.base_crit_rate = master.base_crit_rate;
            ent.base_crit_dmg = master.base_crit_dmg;
            ent.base_outgoing_healing = master.base_outgoing_healing;
            ent.base_effect_res = master.base_effect_res;
            ent.base_effect_hit_rate = master.base_effect_hit_rate;
            ent.base_break_effect = master.base_break_effect;
            ent.base_err = master.base_err;
            ent.base_dmg_boost = master.base_dmg_boost;
            ent.base_elem_dmg_boost = master.base_elem_dmg_boost;
            ent.base_elation = master.base_elation;
            ent.base_aggro = master.base_aggro;
            ent.in_deathrattle_limbo = false;
            ent.deathrattle_stripped = false;
            ent.vm_limbo_pending = false;
            ent.is_unselectable = false;
            ent.unselectable_by_teams.clear();
            ent.static_unselectable = false;
            ent.static_unselectable_by_teams.clear();
            ent.locked_hp_thresholds.clear();
            if was_dead {
                self.next_spawn_seq += 1;
                ent.spawn_seq = self.next_spawn_seq;
                self.entities.push(ent);
            } else {
                self.entities[pos] = ent;
            }
        } else {
            let eid = EntityId(self.next_summon_eid);
            self.next_summon_eid += 1;
            let mut ent = Entity::new(eid, bp.name.clone(), eff_speed, sv_max_hp, false);
            ent.avatar_id = sv_id as u32;
            ent.level = master.level;
            ent.element = master.element.clone();
            ent.path = master.path.clone();
            ent.eidolon = master.eidolon;
            ent.is_memosprite = true;
            ent.is_player_controlled = bp.is_player_controlled;
            ent.master_name = Some(ctx.caster_id.clone());
            ent.have_action_delay = sv_speed > 0.0;
            ent.base_white_speed = sv_white_speed;
            ent.base_white_hp = sv_white_hp;
            ent.max_energy = 0.0;
            ent.energy = 0.0;
            ent.distance_remaining = init_dist;
            ent.base_atk = master.base_atk;
            ent.base_white_atk = master.base_white_atk;
            ent.base_def = master.base_def;
            ent.base_white_def = master.base_white_def;
            ent.base_crit_rate = master.base_crit_rate;
            ent.base_crit_dmg = master.base_crit_dmg;
            ent.base_outgoing_healing = master.base_outgoing_healing;
            ent.base_effect_res = master.base_effect_res;
            ent.base_effect_hit_rate = master.base_effect_hit_rate;
            ent.base_break_effect = master.base_break_effect;
            ent.base_err = master.base_err;
            ent.base_dmg_boost = master.base_dmg_boost;
            ent.base_elem_dmg_boost = master.base_elem_dmg_boost;
            ent.base_elation = master.base_elation;
            ent.base_aggro = master.base_aggro;
            self.next_spawn_seq += 1;
            ent.spawn_seq = self.next_spawn_seq;
            self.entities.push(ent);
        }

        for (&dk, &dv) in &bp.initial_dynamics {
            self.entity_dynamics.insert((bp.name.clone(), dk), dv);
        }
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                let val = self.eval_dynamic_value(Some(dv), ctx, 0.0);
                self.entity_dynamics.insert((bp.name.clone(), dh), val);
            }
        }
        self.control_skill_mapping
            .retain(|(oid, _), _| oid != &bp.name);
        self.turn_control_skill_snapshot.remove(&bp.name);
        if let Some(e) = self.get_entity_mut(&bp.name) {
            e.hp_explicitly_set = false;
            e.in_servant_init = true;
        }
        self.sync_views();

        let mut triggered: FxHashSet<String> = FxHashSet::default();
        for ab_name in bp
            .ability_list
            .iter()
            .filter(|a| a.contains("PassiveSkill"))
            .chain(bp.passive_start_abilities.iter())
        {
            if ab_name.is_empty()
                || !triggered.insert(ab_name.clone())
                || !self.bundle.abilities.contains_key(ab_name)
            {
                continue;
            }
            let mut sub = ExecutionContext::new(&bp.name, ab_name);
            sub.ability_target_ids = vec![bp.name.clone()];
            sub.modifier_owner_id = Some(bp.name.clone());
            self.execute_ability(ab_name, sub, "OnStart")?;
        }
        if let Some(e) = self.get_entity_mut(&bp.name) {
            e.in_servant_init = false;
            if sv_speed <= 0.0 {
                e.distance_remaining = 1e12;
            }
        }
        self.sync_views();

        let mut listen_ctx = ExecutionContext::new(&bp.name, "");
        listen_ctx.param_entity_id = Some(bp.name.clone());
        self.dispatch_event("OnListenCharacterCreate", None, &mut listen_ctx)?;
        self.attach_halos_to_new_entity(&bp.name)?;

        let full_hp = self.calculate_entity_stat(&bp.name, StatType::MaxHpPercent, false, None);
        if full_hp > 0.0 {
            if let Some(e) = self.get_entity_mut(&bp.name) {
                if !e.hp_explicitly_set {
                    e.current_hp = full_hp;
                } else if e.current_hp > full_hp {
                    e.current_hp = full_hp;
                }
            }
        }
        self.newly_summoned_servants
            .push((bp.name.clone(), bp.clone()));
        self.sync_views();

        if let Some(Value::Array(on_create)) = map.get("OnServantCreate") {
            if !on_create.is_empty() {
                let mut create_ctx = ctx.clone_with_param(Some(bp.name.clone()));
                self.execute_tasks(on_create, &mut create_ctx)?;
            }
        }
        self.sync_views();
        Ok(())
    }

    fn exec_attach_avatar_change(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let src_id = ctx
            .modifier_owner_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(ctx.caster_id.as_str())
            .to_string();
        let Some(source) = self.get_entity(&src_id).cloned() else {
            return Ok(());
        };
        if source.avatar_change_target_id.is_some() {
            return Ok(());
        }
        let new_avatar_id = self
            .eval_dynamic_value(map.get("NewAvatarID"), ctx, 0.0)
            .round() as i32;
        if new_avatar_id <= 0 {
            return Ok(());
        }
        let new_name = format!("UID_{new_avatar_id}");
        self.entities.retain(|e| e.name != new_name);

        let eid = EntityId(self.next_summon_eid);
        self.next_summon_eid += 1;
        let mut new_ent = Entity::new(
            eid,
            new_name.clone(),
            source.base_speed,
            source.base_max_hp,
            false,
        );
        new_ent.avatar_id = new_avatar_id as u32;
        new_ent.level = source.level;
        new_ent.path = source.path.clone();
        new_ent.base_white_hp = source.base_white_hp;
        new_ent.base_atk = source.base_atk;
        new_ent.base_white_atk = source.base_white_atk;
        new_ent.base_def = source.base_def;
        new_ent.base_white_def = source.base_white_def;
        new_ent.base_white_speed = source.base_white_speed;
        new_ent.base_crit_rate = source.base_crit_rate;
        new_ent.base_crit_dmg = source.base_crit_dmg;
        new_ent.base_err = source.base_err;
        new_ent.max_energy = source.max_energy;
        new_ent.is_avatar_change_target = true;
        new_ent.avatar_change_source_id = Some(source.name.clone());
        new_ent.avatar_change_group = str_val(map.get("ConfigGroupName"));
        new_ent.policy = "A".to_string();
        self.next_spawn_seq += 1;
        new_ent.spawn_seq = self.next_spawn_seq;

        if let Some(src_mut) = self.get_entity_mut(&source.name) {
            src_mut.avatar_change_target_id = Some(new_name.clone());
            src_mut.saved_unselectable_before_avatar_change = Some(src_mut.is_unselectable);
            src_mut.saved_distance_before_avatar_change = Some(src_mut.distance_remaining);
            src_mut.is_unselectable = true;
            src_mut.distance_remaining = 1e12;
        }
        self.entities.push(new_ent);
        self.sync_views();

        // Copy non-debuff, non-self-cast, non-halo HP modifiers from source to new_name
        let copy_candidates: Vec<(String, String, String, Option<f64>, FxHashMap<i32, f64>)> = self
            .modifier_engine
            .get_owner_modifier_uids(&source.name, None)
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed
                    || m.properties.is_empty()
                    || m.caster_id == source.name
                    || m.status_type == "Debuff"
                    || m.halo_parent_uid.is_some()
                    || !(m.properties.contains_key("HPAddedRatio")
                        || m.properties.contains_key("HPDelta"))
                {
                    return None;
                }
                let cfg_ok = self
                    .bundle
                    .lookup_modifier(&m.name, &m.ability_name)
                    .map(|mc| {
                        mc.callbacks_by_event.keys().all(|ev| {
                            matches!(ev.as_str(), "OnCreate" | "OnStack" | "OnDestroy")
                        })
                    })
                    .unwrap_or(true);
                if !cfg_ok {
                    return None;
                }
                Some((
                    m.name.clone(),
                    m.caster_id.clone(),
                    m.ability_name.clone(),
                    m.life_time,
                    m.dynamic_values.clone(),
                ))
            })
            .collect();
        for (mname, mcaster, mab, mlt, mdyn) in copy_candidates {
            let copy_ctx = ExecutionContext::new(mcaster, mab);
            let _ = self.add_modifier_with_lifecycle(
                &new_name,
                &mname,
                &mname,
                mlt,
                Some(1),
                None,
                false,
                None,
                false,
                mdyn,
                FxHashMap::default(),
                &copy_ctx,
            );
        }
        let max_hp1 = self.calculate_entity_stat(&new_name, StatType::MaxHpPercent, false, None);
        if max_hp1 > 0.0 {
            if let Some(e) = self.get_entity_mut(&new_name) {
                e.current_hp = max_hp1;
            }
        }

        let bp_opt = self.avatar_change_blueprints.get(&new_avatar_id).cloned();
        if let Some(ref bp) = bp_opt {
            for (&dh, &dv) in &bp.initial_dynamics {
                self.entity_dynamics.insert((new_name.clone(), dh), dv);
            }
        }

        self.sync_views();
        let mut create_listen_ctx = ExecutionContext::new(&new_name, "");
        create_listen_ctx.param_entity_id = Some(new_name.clone());
        self.dispatch_event("OnListenCharacterCreate", None, &mut create_listen_ctx)?;
        self.attach_halos_to_new_entity(&new_name)?;
        let mut btype_ctx = ExecutionContext::new(&new_name, "");
        btype_ctx.param_entity_id = Some(new_name.clone());
        self.dispatch_event("OnListenAvatarBaseTypeChange", None, &mut btype_ctx)?;
        let max_hp2 = self.calculate_entity_stat(&new_name, StatType::MaxHpPercent, false, None);
        if max_hp2 > 0.0 {
            if let Some(e) = self.get_entity_mut(&new_name) {
                e.current_hp = max_hp2;
            }
        }
        self.sync_views();

        if let Some(Value::Array(on_create)) = map.get("OnNewAvatarCreate") {
            if !on_create.is_empty() {
                let mut create_ctx = ctx.clone_with_param(Some(new_name.clone()));
                self.execute_tasks(on_create, &mut create_ctx)?;
            }
        }

        if let Some(ref bp) = bp_opt {
            if !bp.passive_ability.is_empty() && self.bundle.abilities.contains_key(&bp.passive_ability) {
                let mut sub = ExecutionContext::new(&new_name, &bp.passive_ability);
                sub.ability_target_ids = vec![new_name.clone()];
                sub.modifier_owner_id = Some(new_name.clone());
                self.execute_ability(&bp.passive_ability, sub, "OnStart")?;
            }
        }
        self.sync_views();
        Ok(())
    }

    fn exec_detach_avatar_change(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views();
        let targets = resolve_target_type(self, map.get("NewAvatar"), ctx);
        for tid in targets {
            let (already_detaching, src_id) = match self.get_entity(&tid) {
                Some(e) => (e.detaching_avatar_change, e.avatar_change_source_id.clone()),
                None => continue,
            };
            if already_detaching {
                continue;
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                e.detaching_avatar_change = true;
            }
            if let Some(ref sid) = src_id {
                if let Some(source) = self.get_entity_mut(sid) {
                    source.avatar_change_target_id = None;
                    source.is_unselectable = source
                        .saved_unselectable_before_avatar_change
                        .unwrap_or(false);
                    if let Some(sd) = source.saved_distance_before_avatar_change {
                        source.distance_remaining = sd;
                    }
                }
                let sheep_uids: Vec<u64> = self
                    .modifier_engine
                    .get_owner_modifier_uids(sid, None)
                    .into_iter()
                    .filter(|&uid| {
                        self.modifier_engine
                            .get_modifier(uid)
                            .is_some_and(|m| m.name.contains("SheepStatus"))
                    })
                    .collect();
                for uid in sheep_uids {
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                e.current_hp = 0.0;
                e.distance_remaining = 1e12;
            }
            self.entities.retain(|e| e.name != tid);
            self.sync_views();
            self.modifier_engine.destroy_all_for_entity(&self.bundle, &tid);
            let mut die_ctx = ExecutionContext::new(&tid, "");
            die_ctx.param_entity_id = Some(tid.clone());
            self.dispatch_event("OnListenCharacterDie", None, &mut die_ctx)?;
            self.sync_views();
        }
        Ok(())
    }

    fn exec_heal_hp(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        if targets.is_empty() {
            return Ok(());
        }
        let formula_type_opt = map.get("FormulaType").and_then(Value::as_str);
        let formula_type = formula_type_opt.unwrap_or("HealByHealerMaxHP");
        let pct = self.eval_dynamic_value(map.get("HealPercentage"), ctx, 0.0);
        let flat = self.eval_dynamic_value(
            map.get("ModifyValue").or_else(|| map.get("HealValue")),
            ctx,
            0.0,
        );
        let caster_id = ctx.caster_id.clone();
        let snap_healer_max_hp =
            self.calculate_entity_stat(&caster_id, StatType::MaxHpPercent, false, None);
        let snap_healer_def = self.calculate_entity_stat(&caster_id, StatType::Def, false, None);
        let snap_healer_atk =
            self.calculate_entity_stat(&caster_id, StatType::AtkBase, false, None);
        let legacy_prop = map.get("HealProperty").and_then(Value::as_str);

        for tid in targets {
            let cur_hp = match self.get_entity(&tid) {
                Some(e) if e.current_hp > 0.0 => e.current_hp,
                _ => continue,
            };
            if self
                .modifier_engine
                .has_behavior_flag(&tid, "DisableHealHP", None)
            {
                continue;
            }
            let base_heal = if formula_type_opt.is_none() && legacy_prop.is_some() {
                let base_stat = match legacy_prop.unwrap_or("MaxHP") {
                    "Attack" => snap_healer_atk,
                    "Defence" => snap_healer_def,
                    _ => snap_healer_max_hp,
                };
                base_stat * pct + flat
            } else {
                match formula_type {
                    "HealByHealerMaxHP" => snap_healer_max_hp * pct + flat,
                    "HealByTargetMaxHP" => {
                        let tgt_max = self.calculate_entity_stat(
                            &tid,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        );
                        tgt_max * pct + flat
                    }
                    "HealByTargetLostHP" => {
                        let tgt_max = self.calculate_entity_stat(
                            &tid,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        );
                        (tgt_max - cur_hp).max(0.0) * pct + flat
                    }
                    "HealByBaseValue" => flat,
                    "HealByHealerDefence" => snap_healer_def * pct + flat,
                    "HealByHealerAttack" => snap_healer_atk * pct + flat,
                    _ => snap_healer_max_hp * pct + flat,
                }
            };

            let mut heal_data: FxHashMap<String, f64> = FxHashMap::default();
            heal_data.insert("HealRatioAdded".to_string(), 0.0);
            heal_data.insert("BaseHeal".to_string(), base_heal);
            heal_data.insert("HealValue".to_string(), 0.0);
            heal_data.insert("ActualHealValue".to_string(), 0.0);
            heal_data.insert("OverflowHealValue".to_string(), 0.0);

            let mut pre_deal_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            pre_deal_ctx.current_skill_type = ctx.current_skill_type.clone();
            pre_deal_ctx.current_attack_type = ctx.current_attack_type.clone();
            pre_deal_ctx.param_entity_id = Some(tid.clone());
            pre_deal_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnBeforeDealHeal", Some(&caster_id), &mut pre_deal_ctx)?;
            let heal_data = pre_deal_ctx.heal_data.unwrap_or_default();

            let mut pre_recv_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            pre_recv_ctx.current_skill_type = ctx.current_skill_type.clone();
            pre_recv_ctx.current_attack_type = ctx.current_attack_type.clone();
            pre_recv_ctx.param_entity_id = Some(caster_id.clone());
            pre_recv_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnBeforeBeingHeal", Some(&tid), &mut pre_recv_ctx)?;
            let mut heal_data = pre_recv_ctx.heal_data.unwrap_or_default();

            let final_heal = if formula_type == "HealByBaseValue" {
                base_heal.max(0.0)
            } else {
                let cur_ohb =
                    self.calculate_entity_stat(&caster_id, StatType::OutgoingHealing, false, None);
                let heal_ratio_added = heal_data.get("HealRatioAdded").copied().unwrap_or(0.0);
                (base_heal * (1.0 + cur_ohb + heal_ratio_added)).max(0.0)
            };

            let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
            let mut actual_heal = 0.0;
            if let Some(e) = self.get_entity_mut(&tid) {
                let before_hp = e.current_hp;
                let neg_cleared = e.negative_hp.min(final_heal);
                e.negative_hp -= neg_cleared;
                let rem_heal = (final_heal - neg_cleared).max(0.0);
                e.current_hp += rem_heal;
                e.clamp_hp(max_hp);
                actual_heal = neg_cleared + (e.current_hp - before_hp).max(0.0);
            }
            let overflow = (final_heal - actual_heal).max(0.0);
            heal_data.insert("HealValue".to_string(), final_heal);
            heal_data.insert("ActualHealValue".to_string(), actual_heal);
            heal_data.insert("OverflowHealValue".to_string(), overflow);
            if self.diag_trace_enabled {
                self.delay_diag.push((
                    self.current_av,
                    format!("{}->{}", caster_id, tid),
                    final_heal,
                    actual_heal,
                    "heal".to_string(),
                    ctx.ability_name.clone(),
                    vec![format!("hp={:.1}", self.get_entity(&tid).map(|e| e.current_hp).unwrap_or(0.0))],
                ));
            }

            if actual_heal > 0.0 {
                self.sync_hp_shared_subtargets(&tid);
                self.emit_hp_change(&tid, actual_heal, None, "", false)?;
            }

            let mut post_deal_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            post_deal_ctx.current_skill_type = ctx.current_skill_type.clone();
            post_deal_ctx.current_attack_type = ctx.current_attack_type.clone();
            post_deal_ctx.param_entity_id = Some(tid.clone());
            post_deal_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnAfterDealHeal", Some(&caster_id), &mut post_deal_ctx)?;
            let heal_data = post_deal_ctx.heal_data.unwrap_or_default();

            let mut post_recv_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            post_recv_ctx.current_skill_type = ctx.current_skill_type.clone();
            post_recv_ctx.current_attack_type = ctx.current_attack_type.clone();
            post_recv_ctx.param_entity_id = Some(caster_id.clone());
            post_recv_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnAfterBeingHeal", Some(&tid), &mut post_recv_ctx)?;
        }
        Ok(())
    }

    pub fn resolve_enemy_sp_hit_base(&self, attacker_id: &str, ability_name: &str) -> f64 {
        if self.current_enemy_sp_hit_base > 0.0 {
            return self.current_enemy_sp_hit_base;
        }
        if !ability_name.is_empty() {
            if let Some(skills) = self.enemy_skill_sp_hit_bases.get(attacker_id) {
                for (sk_key, sp_base) in skills {
                    if !sk_key.is_empty()
                        && (ability_name.contains(&format!("_{}_", sk_key))
                            || ability_name.ends_with(&format!("_{}", sk_key)))
                    {
                        return *sp_base;
                    }
                }
            }
        }
        0.0
    }

    /// Dispatch `OnHPChange` and `OnListenHPChange` (1-to-1 with `runtime.py::on_hp_lost`/`on_heal_applied`).
    pub fn emit_hp_change(
        &mut self,
        target_id: &str,
        delta: f64,
        attacker_id: Option<&str>,
        attack_type: &str,
        by_damage: bool,
    ) -> Result<(), String> {
        if delta == 0.0 {
            return Ok(());
        }
        let mut hp_ctx = ExecutionContext::new(target_id.to_string(), "");
        hp_ctx.change_value = delta;
        if by_damage {
            hp_ctx.param_entity_id = attacker_id.map(str::to_string);
            hp_ctx.current_attack_type = attack_type.to_string();
            hp_ctx.param_flags.push("IsHPChangeByDamage".to_string());
        }
        self.dispatch_event("OnHPChange", Some(target_id), &mut hp_ctx)?;

        let mut listen_ctx = ExecutionContext::new(target_id.to_string(), "");
        listen_ctx.param_entity_id = Some(target_id.to_string());
        listen_ctx.change_value = delta;
        if by_damage {
            listen_ctx.current_attack_type = attack_type.to_string();
            listen_ctx.param_flags.push("IsHPChangeByDamage".to_string());
        }
        self.dispatch_event("OnListenHPChange", None, &mut listen_ctx)?;
        Ok(())
    }

    fn set_entity_dynamic_and_notify(
        &mut self,
        entity_id: &str,
        key_hash: i32,
        new_val: f64,
    ) -> Result<(), String> {
        let old_val = self
            .entity_dynamics
            .insert((entity_id.to_string(), key_hash), new_val)
            .unwrap_or(0.0);
        self.check_dynamic_value_changes(Some(entity_id), None, key_hash, old_val, new_val)
    }

    pub fn can_consume_sp_with_boost(&self, actor_id: &str, cost: i32) -> bool {
        if cost <= 0 {
            return true;
        }
        let extra = self.entity_boost_points.get(actor_id).copied().unwrap_or(0.0).max(0.0) as i32;
        (self.sp.current_sp + extra) >= cost
    }

    pub fn consume_sp_with_boost(&mut self, actor_id: &str, amount: i32, reason: &str) -> bool {
        if amount <= 0 {
            return true;
        }
        let mut need = amount;
        let mut used_extra = 0i32;
        if let Some(&avail_raw) = self.entity_boost_points.get(actor_id) {
            let avail_extra = avail_raw.max(0.0) as i32;
            used_extra = need.min(avail_extra);
            if used_extra > 0 {
                self.entity_boost_points
                    .insert(actor_id.to_string(), (avail_extra - used_extra).max(0) as f64);
                need -= used_extra;
            }
        }
        let ok = if need > 0 {
            self.sp.consume(need, actor_id, reason, self.current_av)
        } else {
            true
        };
        if used_extra > 0 {
            let _ = self.check_property_changes(Some(actor_id));
        }
        ok
    }

    /// Pre-populate `last_apc_val` and `range_states` on all active modifiers after snapshot restore.
    pub fn seed_property_watches(&mut self) {
        self.sync_views();
        let uids = self.modifier_engine.all_active_uids();
        for uid in uids {
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            let (apc_list, dvc_list) = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) => (def.on_property_change.clone(), def.on_dynamic_value_change.clone()),
                None => continue,
            };
            let mut ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
            ctx.modifier_owner_id = Some(owner_id.clone());
            ctx.modifier_uid = Some(uid);
            for (w_idx, watch) in apc_list.iter().enumerate() {
                let cur_val = self.read_property_mut(&owner_id, &watch.property);
                self.last_apc_val.insert((uid, w_idx), cur_val);
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &ctx), 1e18);
                    let in_range = cur_val >= lo - 1e-9 && cur_val <= hi + 1e-9;
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(("apc".to_string(), w_idx, r_idx), in_range);
                    }
                }
            }
            for (w_idx, watch) in dvc_list.iter().enumerate() {
                let cur_val = if watch.scope_is_caster {
                    self.entity_dynamics
                        .get(&(caster_id.clone(), watch.key_hash))
                        .copied()
                        .unwrap_or(0.0)
                } else {
                    self.modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| {
                            m.resolve_bound_value(watch.key_hash)
                                .or_else(|| m.dynamic_values.get(&watch.key_hash).copied())
                        })
                        .or_else(|| self.entity_dynamics.get(&(owner_id.clone(), watch.key_hash)).copied())
                        .unwrap_or(0.0)
                };
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &ctx), 1e18);
                    let in_range = cur_val >= lo - 1e-9 && cur_val <= hi + 1e-9;
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(("dvc".to_string(), w_idx, r_idx), in_range);
                    }
                }
            }
        }
    }

    /// Check `OnAbilityPropertyChange` watchers when stats change (defers while `apc_defer_depth > 0`).
    pub fn check_property_changes(&mut self, changed_owner: Option<&str>) -> Result<(), String> {
        if self.apc_defer_depth > 0 {
            if let Some(co) = changed_owner {
                self.dirty_apc_entities.insert(co.to_string());
            } else {
                for eid in self.entities.iter().map(|e| e.name.clone()) {
                    self.dirty_apc_entities.insert(eid);
                }
            }
            return Ok(());
        }
        self.check_property_changes_immediate(changed_owner)
    }

    /// Flush all entities whose `OnAbilityPropertyChange` checks were deferred.
    pub fn flush_dirty_apc(&mut self) -> Result<(), String> {
        while !self.dirty_apc_entities.is_empty() {
            let mut batch: Vec<(usize, String)> = self
                .dirty_apc_entities
                .drain()
                .map(|eid| {
                    let idx = self
                        .entities
                        .iter()
                        .position(|e| e.name == eid)
                        .unwrap_or(usize::MAX);
                    (idx, eid)
                })
                .collect();
            batch.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, eid) in batch {
                self.check_property_changes_immediate(Some(&eid))?;
            }
        }
        Ok(())
    }

    fn check_property_changes_immediate(&mut self, changed_owner: Option<&str>) -> Result<(), String> {
        if self.watch_depth >= 8 {
            return Ok(());
        }
        self.watch_depth += 1;
        let uids = self.modifier_engine.all_active_uids();
        let mut res = Ok(());
        for uid in uids {
            if res.is_err() {
                break;
            }
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            if changed_owner.is_some_and(|co| co != owner_id) {
                continue;
            }
            let apc_list = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) if !def.on_property_change.is_empty() => def.on_property_change.clone(),
                _ => continue,
            };
            for (w_idx, watch) in apc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                let cur_val = self.read_property_mut(&owner_id, &watch.property);
                let prev_opt = self.last_apc_val.insert((uid, w_idx), cur_val);
                if prev_opt.is_some_and(|pv| (pv - cur_val).abs() < 1e-9) {
                    continue;
                }
                let delta = cur_val - prev_opt.unwrap_or(cur_val);
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    if res.is_err() {
                        break;
                    }
                    let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                    cb_ctx.modifier_owner_id = Some(owner_id.clone());
                    cb_ctx.modifier_uid = Some(uid);
                    cb_ctx.param_entity_id = Some(owner_id.clone());
                    cb_ctx.change_value = delta;
                    cb_ctx.change_raw_delta = delta;
                    cb_ctx.change_clamped_add = delta;
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                    let in_range = cur_val >= lo - 1e-9 && cur_val <= hi + 1e-9;
                    let key = ("apc".to_string(), w_idx, r_idx);
                    let was_in = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.range_states.get(&key).copied())
                        .unwrap_or(false);
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(key, in_range);
                    }
                    if !was_in && in_range && !rng.on_enter.is_empty() {
                        res = self.execute_tasks(&rng.on_enter, &mut cb_ctx);
                    } else if was_in && !in_range && !rng.on_exit.is_empty() {
                        res = self.execute_tasks(&rng.on_exit, &mut cb_ctx);
                    }
                    if res.is_ok() && (in_range || rng.trigger_clamped_change) && !rng.on_change.is_empty() {
                        res = self.execute_tasks(&rng.on_change, &mut cb_ctx);
                    }
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }

    /// Check `OnDynamicValueChange` watchers when an entity or modifier dynamic value changes.
    pub fn check_dynamic_value_changes(
        &mut self,
        target_entity: Option<&str>,
        mod_uid: Option<u64>,
        key_hash: i32,
        old_val: f64,
        new_val: f64,
    ) -> Result<(), String> {
        if (new_val - old_val).abs() < 1e-12 || self.watch_depth >= 8 {
            return Ok(());
        }
        self.watch_depth += 1;
        let uids = match mod_uid {
            Some(u) => vec![u],
            None => self.modifier_engine.all_active_uids(),
        };
        let mut res = Ok(());
        let delta = new_val - old_val;
        for uid in uids {
            if res.is_err() {
                break;
            }
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            let dvc_list = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) if !def.on_dynamic_value_change.is_empty() => def.on_dynamic_value_change.clone(),
                _ => continue,
            };
            for (w_idx, watch) in dvc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                if watch.key_hash != key_hash {
                    continue;
                }
                if let Some(te) = target_entity {
                    let expected = if watch.scope_is_caster {
                        caster_id.as_str()
                    } else {
                        owner_id.as_str()
                    };
                    if expected != te {
                        continue;
                    }
                }
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    if res.is_err() {
                        break;
                    }
                    let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                    cb_ctx.modifier_owner_id = Some(owner_id.clone());
                    cb_ctx.modifier_uid = Some(uid);
                    cb_ctx.param_entity_id = Some(owner_id.clone());
                    cb_ctx.change_value = delta;
                    cb_ctx.change_raw_delta = delta;
                    cb_ctx.change_clamped_add = delta;
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                    let in_range = new_val >= lo - 1e-9 && new_val <= hi + 1e-9;
                    let key = ("dvc".to_string(), w_idx, r_idx);
                    let was_in = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.range_states.get(&key).copied())
                        .unwrap_or(false);
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(key, in_range);
                    }
                    if !was_in && in_range && !rng.on_enter.is_empty() {
                        res = self.execute_tasks(&rng.on_enter, &mut cb_ctx);
                    } else if was_in && !in_range && !rng.on_exit.is_empty() {
                        res = self.execute_tasks(&rng.on_exit, &mut cb_ctx);
                    }
                    if res.is_ok() && (in_range || rng.trigger_clamped_change) && !rng.on_change.is_empty() {
                        res = self.execute_tasks(&rng.on_change, &mut cb_ctx);
                    }
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }

    pub fn modify_elation_points(&mut self, value: f64, is_set: bool) -> Result<(), String> {
        let old_val = self.elation_points;
        let trunc_val = if value >= 0.0 {
            (value + 1e-9).floor()
        } else {
            (value - 1e-9).ceil()
        };
        let new_val = if is_set {
            trunc_val.max(0.0)
        } else {
            (old_val + trunc_val).max(0.0)
        };
        let actual_delta = new_val - old_val;
        self.elation_points = new_val;
        self.check_elation_point_changes(old_val, new_val, actual_delta)
    }

    pub fn check_elation_point_changes(
        &mut self,
        old_val: f64,
        new_val: f64,
        delta: f64,
    ) -> Result<(), String> {
        if self.watch_depth >= 8 {
            return Ok(());
        }
        self.watch_depth += 1;
        let uids = self.modifier_engine.all_active_uids();
        let mut res = Ok(());
        for uid in uids {
            if res.is_err() {
                break;
            }
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| {
                    (
                        m.owner_id.clone(),
                        m.caster_id.clone(),
                        m.name.clone(),
                        m.ability_name.clone(),
                    )
                })
            else {
                continue;
            };
            let epc_list = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) if !def.on_elation_point_change.is_empty() => {
                    def.on_elation_point_change.clone()
                }
                _ => continue,
            };
            for (r_idx, rng) in epc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                cb_ctx.modifier_owner_id = Some(owner_id.clone());
                cb_ctx.modifier_uid = Some(uid);
                cb_ctx.param_entity_id = Some(owner_id.clone());
                cb_ctx.change_value = delta;
                cb_ctx.change_raw_delta = delta;
                cb_ctx.change_clamped_add = delta;
                let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                let now_in = new_val >= lo - 1e-9 && new_val <= hi + 1e-9;
                let default_was_in = old_val >= lo - 1e-9 && old_val <= hi + 1e-9;
                let key = ("epc".to_string(), 0, r_idx);
                let was_in = self
                    .modifier_engine
                    .get_modifier(uid)
                    .and_then(|m| m.range_states.get(&key).copied())
                    .unwrap_or(default_was_in);
                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                    m.range_states.insert(key, now_in);
                }
                if now_in && !was_in && !rng.on_enter.is_empty() {
                    res = self.execute_tasks(&rng.on_enter, &mut cb_ctx);
                }
                if res.is_ok() && now_in && !rng.on_change.is_empty() {
                    res = self.execute_tasks(&rng.on_change, &mut cb_ctx);
                }
                if res.is_ok() && !now_in && was_in && !rng.on_exit.is_empty() {
                    res = self.execute_tasks(&rng.on_exit, &mut cb_ctx);
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }
}

impl TargetWorld for BattleWorld {
    fn entities(&self) -> &[TargetEntityView] {
        &self.entity_views
    }

    fn current_turn_entity(&self) -> Option<&str> {
        self.current_turn_entity.as_deref()
    }

    fn override_turn_action_entity(&self) -> Option<&str> {
        self.override_turn_action_entity_id.as_deref()
    }

    fn named_targets(&self, name: &str) -> Option<&[String]> {
        self.named_targets_map.get(name).map(Vec::as_slice)
    }

    fn dynamic_entity_params(&self, owner_id: &str, key: &str) -> Option<&[String]> {
        self.dynamic_entity_params
            .get(&(owner_id.to_string(), key.to_string()))
            .map(Vec::as_slice)
    }

    fn modifier_caster_id(&self, mod_uid: u64) -> Option<&str> {
        self.modifier_engine
            .get_modifier(mod_uid)
            .map(|m| m.caster_id.as_str())
    }

    fn eval_dynamic_num(&self, spec: &Value, ctx: &ExecutionContext, default: f64) -> f64 {
        self.eval_dynamic_value(Some(spec), ctx, default)
    }

    fn eval_filter_predicate(&self, pred: &Value, ctx: &ExecutionContext) -> bool {
        eval_predicate(self, Some(pred), ctx).unwrap_or(false)
    }

    fn include_limbo(&self) -> bool {
        self.include_limbo
    }

    fn include_phase_limbo(&self) -> bool {
        self.include_phase_limbo
    }

    fn has_any_modifier(&self, entity_id: &str) -> bool {
        self.modifier_engine
            .by_owner
            .get(entity_id)
            .is_some_and(|v| !v.is_empty())
    }

    fn is_pending_dead_enemy(&self, entity_id: &str) -> bool {
        self.pending_dying_entities
            .iter()
            .any(|(id, _)| id == entity_id)
    }

    fn resolve_global_target_alias(&self, name: &str) -> Option<&Value> {
        self.bundle.global_target_aliases.get(name)
    }

    fn relation_group_map(&self, rel: &str) -> Option<&FxHashMap<String, String>> {
        self.relation_groups.get(rel).or_else(|| {
            if rel == "HPShare" {
                Some(&self.hp_shared_groups)
            } else {
                None
            }
        })
    }

    fn elation_time_units(&self) -> &[String] {
        &self.elation_time_units
    }

    fn enemy_blast_adjoin(&self, caster_id: &str, primary_id: &str) -> Option<Vec<String>> {
        if self.enemy_target_plan.is_empty() {
            return None;
        }
        let extract_adjoin = |subs: &[Vec<String>]| -> Option<Vec<String>> {
            let tlist = subs
                .get(self.current_enemy_sub_idx)
                .or_else(|| subs.first())?;
            let mut out: Vec<String> = Vec::new();
            for t in tlist {
                if t != primary_id && !out.iter().any(|x| x == t) {
                    if self
                        .get_entity(t)
                        .is_some_and(|e| !e.is_enemy && e.current_hp > 0.0)
                    {
                        out.push(t.clone());
                    }
                }
            }
            Some(out)
        };
        if let Some(pidx) = self.current_enemy_plan_idx {
            if let Some((_, _, subs)) = self.enemy_target_plan.get(pidx) {
                return extract_adjoin(subs);
            }
        }
        let now_av = self.current_av;
        for (p_av, p_enemy, subs) in &self.enemy_target_plan {
            if (p_av - now_av).abs() < 1.0 && (p_enemy.is_empty() || p_enemy == caster_id) {
                if let Some(out) = extract_adjoin(subs) {
                    return Some(out);
                }
            }
        }
        None
    }

    fn entity_elation_priority(&self, entity_id: &str) -> i32 {
        self.entity_elation_skills
            .get(entity_id)
            .and_then(|v| v.first())
            .map(|s| s.priority)
            .unwrap_or(9999)
    }

    fn entity_property(&self, entity_id: &str, prop_name: &str) -> f64 {
        self.read_property(entity_id, prop_name)
    }

    fn pick_enemy_retarget(&self, caster_id: &str, candidates: &[String]) -> Option<String> {
        self.pick_enemy_retarget_oracle(caster_id, candidates)
    }
    fn pick_ally_retarget(&self, caster_id: &str, candidates: &[String]) -> Option<String> {
        self.pick_ally_retarget_oracle(caster_id, candidates)
    }
}

impl PredicateWorld for BattleWorld {
    fn get_dynamic_value(&self, entity_id: &str, key_hash: i32, ctx: &ExecutionContext) -> f64 {
        if let Some(td) = &ctx.template_dynamics {
            if let Some(&v) = td.get(&key_hash) {
                return v;
            }
        }
        if let Some(&v) = ctx.local_dynamics.get(&key_hash) {
            return v;
        }
        let mut mod_ability: Option<&str> = None;
        if let Some(uid) = ctx.modifier_uid {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                if let Some(bv) = m.resolve_bound_value(key_hash) {
                    return bv;
                }
                if let Some(&v) = m.dynamic_values.get(&key_hash) {
                    return v;
                }
                if !m.ability_name.is_empty() {
                    mod_ability = Some(m.ability_name.as_str());
                }
            }
        }
        let eff_ab = if !ctx.ability_name.is_empty() {
            ctx.ability_name.as_str()
        } else {
            mod_ability.unwrap_or("")
        };
        if !eff_ab.is_empty() {
            if let Some(&v) = self.equip_dynamics.get(&(entity_id.to_string(), eff_ab.to_string(), key_hash)) {
                return v;
            }
            if let Some(master) = self.get_entity(entity_id).and_then(|e| e.master_name.as_deref()) {
                if let Some(&v) = self.equip_dynamics.get(&(master.to_string(), eff_ab.to_string(), key_hash)) {
                    return v;
                }
            }
        }
        if let Some(&v) = self.entity_dynamics.get(&(entity_id.to_string(), key_hash)) {
            return v;
        }
        if let Some(master) = self.get_entity(entity_id).and_then(|e| e.master_name.as_deref()) {
            if let Some(&v) = self.entity_dynamics.get(&(master.to_string(), key_hash)) {
                return v;
            }
        }
        self.resolve_hash_value(key_hash, ctx)
    }

    fn has_modifier(&self, owner_id: &str, mod_name: &str, caster_filter: Option<&str>) -> bool {
        self.modifier_engine.has_modifier(owner_id, mod_name, caster_filter)
    }

    fn has_behavior_flag(
        &self,
        owner_id: &str,
        flag: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> bool {
        if flag == "Break"
            && caster_filter.is_none()
            && self.get_entity(owner_id).is_some_and(|e| e.is_broken)
        {
            return true;
        }
        self.modifier_engine
            .has_behavior_flag(owner_id, flag, caster_filter)
    }

    fn read_modifier_value(
        &self,
        owner_id: &str,
        mod_name: &str,
        value_type: &str,
        ctx_mod_uid: Option<u64>,
    ) -> Option<f64> {
        if mod_name.is_empty() {
            return ctx_mod_uid
                .and_then(|u| self.modifier_engine.get_modifier(u))
                .map(|m| m.read_value(value_type));
        }
        let uids = self
            .modifier_engine
            .get_owner_modifier_uids(owner_id, Some(mod_name));
        uids.first()
            .and_then(|&u| self.modifier_engine.get_modifier(u))
            .map(|m| m.read_value(value_type))
    }

    fn read_modifier_dynamic(&self, mod_uid: u64, key_hash: i32) -> f64 {
        self.modifier_engine
            .get_modifier(mod_uid)
            .and_then(|m| {
                m.resolve_bound_value(key_hash)
                    .or_else(|| m.dynamic_values.get(&key_hash).copied())
            })
            .unwrap_or(0.0)
    }

    fn is_modifier_alive(&self, mod_uid: u64) -> bool {
        self.modifier_engine.get_modifier(mod_uid).is_some()
    }

    fn count_status_by_type(
        &self,
        owner_id: &str,
        status_type: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> usize {
        let uids = self.modifier_engine.get_owner_modifier_uids(owner_id, None);
        uids.into_iter()
            .filter(|&u| {
                self.modifier_engine.get_modifier(u).is_some_and(|m| {
                    m.status_type == status_type
                        && caster_filter.map_or(true, |cf| cf.contains(&m.caster_id))
                })
            })
            .count()
    }

    fn current_sp(&self) -> i32 {
        self.sp.current_sp
    }

    fn current_wave(&self) -> i32 {
        self.current_wave
    }

    fn has_more_waves(&self) -> bool {
        self.pending_wave_count > 0
    }

    fn in_elation_time(&self) -> bool {
        self.in_elation_time
    }

    fn elation_points_for_query(&self, owner_id: &str, query_type: Option<&str>) -> f64 {
        if query_type == Some("KGCEIIJFCKE") {
            return self.elation_points as f64;
        }
        if self.in_elation_time && self.elation_time_override_points > 0.0 {
            return self.elation_time_override_points;
        }
        if !self.in_elation_time && !owner_id.is_empty() && owner_id != "__LEVEL__" {
            let echo_pt = self.entity_property(owner_id, "ElationEchoPoint");
            if echo_pt > 0.0 {
                return echo_pt;
            }
        }
        self.elation_points as f64
    }

    fn is_rank_activated(&self, entity_id: &str, trigger_hash: i32) -> bool {
        if self
            .rank_activated
            .contains(&(entity_id.to_string(), trigger_hash))
        {
            return true;
        }
        if let Some(master) = self
            .get_entity(entity_id)
            .and_then(|e| e.master_name.as_deref())
        {
            return self
                .rank_activated
                .contains(&(master.to_string(), trigger_hash));
        }
        false
    }

    fn stage_type(&self) -> &str {
        &self.stage_type
    }
    fn stage_id(&self) -> i32 {
        self.stage_id
    }

    fn eval_random_chance(&self, ctx: &ExecutionContext, chance: f64) -> Option<bool> {
        if chance <= 1e-9 {
            return Some(false);
        }
        let mut rc_res: Option<bool> = None;
        if self.random_chance_oracle_enabled {
            let caster_uid = self
                .get_entity(&ctx.caster_id)
                .map(|e| e.avatar_id as i32)
                .unwrap_or(0);
            if caster_uid != 0 {
                let cur_av = self.current_av;
                let mut oracle = self.random_chance_oracle.lock().unwrap();
                let mut matched = false;
                for entry in oracle.iter_mut() {
                    let (c_av, c_uid, ref mut used) = *entry;
                    if !*used && c_uid == caster_uid && (cur_av - c_av).abs() <= 0.25 {
                        *used = true;
                        matched = true;
                        break;
                    }
                }
                rc_res = Some(matched);
            }
        }
        if chance >= 1.0 - 1e-9 {
            return Some(true);
        }
        if rc_res == Some(true) {
            return Some(true);
        }
        if self.v2_modifier_oracle_enabled {
            let target_id = ctx
                .param_entity_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| ctx.modifier_owner_id.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or("");
            if !target_id.is_empty() {
                if let Some((ref lh_mods, lh_hash)) = self.pending_layer_bonus_hint {
                    if let Some(res) = self.peek_v2_mod_layer_bonus(&ctx.caster_id, target_id, lh_mods, lh_hash, ctx) {
                        return Some(res);
                    }
                }
                if !self.pending_chance_hint_mods.is_empty() {
                    let tgt_is_enemy = self.get_entity(target_id).map(|e| e.is_enemy);
                    let cst_is_enemy = if !ctx.caster_id.is_empty() {
                        self.get_entity(&ctx.caster_id).map(|e| e.is_enemy)
                    } else {
                        None
                    };
                    let is_cross_or_enemy = tgt_is_enemy == Some(true)
                        || (tgt_is_enemy.is_some() && cst_is_enemy.is_some() && tgt_is_enemy != cst_is_enemy);
                    if is_cross_or_enemy {
                        return Some(self.consume_v2_mod_outcome(
                            &ctx.caster_id,
                            target_id,
                            &self.pending_chance_hint_mods,
                            &ctx.ability_name,
                        ));
                    }
                }
            }
        }
        rc_res
    }

    fn current_skill_name(&self) -> &str {
        &self.current_skill_name
    }

    fn is_action_delay_locked_for(&self, target_id: &str, sources: &[String]) -> bool {
        let Some(e) = self.get_entity(target_id) else {
            return false;
        };
        if !e.action_delay_locked {
            return false;
        }
        if sources.is_empty() {
            return true;
        }
        !sources
            .iter()
            .any(|s| e.action_delay_lock_whitelist.contains(s))
    }

    fn regard_as_attack_types(&self, attacker_id: &str, orig_attack_type: &str) -> Vec<String> {
        self.regard_as_attack_types
            .iter()
            .filter_map(|((r_tid, r_orig, _), r_mapped)| {
                if r_tid == attacker_id && r_orig == orig_attack_type {
                    Some(r_mapped.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn has_relation_group(&self, rel: &str) -> bool {
        if rel == "HPShare" {
            !self.hp_shared_groups.is_empty()
        } else {
            self.relation_groups.get(rel).is_some_and(|m| !m.is_empty())
        }
    }

    fn is_relation_group_member(&self, rel: &str, member_type: &str, targets: &[String]) -> bool {
        let rel_map = if rel == "HPShare" {
            Some(&self.hp_shared_groups)
        } else {
            self.relation_groups.get(rel)
        };
        let Some(rm) = rel_map else {
            return false;
        };
        if rm.is_empty() {
            return false;
        }
        match member_type {
            "Main" => targets.iter().any(|tid| rm.values().any(|m| m == tid)),
            "Sub" => targets.iter().any(|tid| rm.contains_key(tid)),
            _ => false,
        }
    }

    fn is_in_character_id_group(&self, group_name: &str, avatar_id: i32) -> bool {
        self.character_id_groups
            .get(group_name)
            .is_some_and(|set| set.contains(&avatar_id))
    }

    fn is_hit_blocked(&self, entity_id: &str) -> bool {
        self.attack_blocked_targets.contains(entity_id)
    }

    fn is_top_action_delay_target(&self, targets: &[String], compare_pool: &[String]) -> bool {
        let mut pool_set: FxHashSet<&str> = FxHashSet::default();
        for tid in compare_pool {
            if let Some(e) = self.get_entity(tid) {
                if (e.current_hp > 0.0 || e.is_infinite_hp)
                    && !e.is_departed
                    && e.have_action_delay
                {
                    pool_set.insert(tid.as_str());
                }
            }
        }
        if pool_set.is_empty() || targets.is_empty() {
            return false;
        }
        let cur = self.current_turn_entity.as_deref();
        let mut ordered: Vec<&TargetEntityView> = self
            .entity_views
            .iter()
            .filter(|v| v.current_hp > 0.0 || v.is_infinite_hp)
            .collect();
        ordered.sort_by(|a, b| {
            let key = |v: &TargetEntityView| {
                let is_cur = if cur == Some(v.name.as_str()) { 0u8 } else { 1u8 };
                if let Some(q_idx) = self.ready_queue.iter().position(|n| n == &v.name) {
                    (is_cur, 0u8, q_idx, 0i64, 0i64, 0usize)
                } else {
                    let av_r4 = (v.remaining_av * 10000.0).round() as i64;
                    let neg_spd = -(v.speed * 10000.0).round() as i64;
                    (is_cur, 1u8, 0usize, av_r4, neg_spd, v.spawn_seq)
                }
            };
            key(a).cmp(&key(b))
        });
        let top_id = ordered
            .into_iter()
            .find(|v| pool_set.contains(v.name.as_str()))
            .map(|v| v.name.as_str());
        top_id.is_some_and(|top| targets.iter().any(|t| t == top))
    }

    fn has_infinite_monster_wave_left(&self) -> bool {
        if !self.is_infinite_wave {
            return false;
        }
        let limit = self.infinite_wave_pool.len().min(self.infinite_wave_max_count);
        if self.infinite_wave_cursor >= limit {
            return false;
        }
        if !self.recorded_formation_slots.is_empty() {
            return true;
        }
        let living_fmt = self
            .entities
            .iter()
            .filter(|e| {
                e.is_enemy
                    && e.current_hp > 0.0
                    && !e.is_stage_controller
                    && !e.is_battle_event
                    && !e.is_countdown
                    && !self.removed_from_formation.contains(&e.name)
            })
            .count();
        living_fmt < self.infinite_wave_max_field.max(1)
    }

    fn check_skill_usage_limit(&self, actor_id: &str, skill_key: &str, delay_req: i64) -> bool {
        if let Some(&(sk_id, tpl_id)) = self
            .skill_meta_for_cooldown
            .get(&(actor_id.to_string(), skill_key.to_string()))
        {
            let gkey = if sk_id > 0 {
                (sk_id, String::new())
            } else {
                (-tpl_id, skill_key.to_string())
            };
            if let Some(&last) = self.global_skill_usage_turn.get(&gkey) {
                return (self.current_turn_id - last) >= delay_req.max(1);
            }
        }
        match self
            .skill_usage_turn
            .get(&(actor_id.to_string(), skill_key.to_string()))
        {
            None => true,
            Some(&last) => (self.current_turn_id - last) >= delay_req.max(1),
        }
    }

    fn in_turn_phase1_end(&self) -> bool {
        self.in_turn_phase1_end
    }

    fn has_active_battle_event_id(&self, event_id: i32) -> bool {
        self.active_battle_event_ids.contains(&event_id)
            || self
                .entities
                .iter()
                .any(|e| (e.is_battle_event || e.is_countdown) && e.avatar_id as i32 == event_id)
    }

    fn has_avatar_or_appended(&self, avatar_id: u32) -> bool {
        self.entities.iter().any(|e| {
            !e.is_enemy
                && !e.is_memosprite
                && !e.is_battle_event
                && !e.is_countdown
                && e.avatar_id == avatar_id
        }) || self.appended_global_avatar_ids.contains(&avatar_id)
    }

    fn check_invasion_target(&self, entity_id: &str) -> bool {
        if let Some(&cached) = self.invasion_target_cache.lock().unwrap().get(entity_id) {
            return cached;
        }
        let Some(e) = self.get_entity(entity_id) else {
            return false;
        };
        if self.invasion_monster_rules.is_empty() {
            return false;
        }
        let rule_key = if self.invasion_monster_rules.contains_key(&e.monster_id) {
            Some(e.monster_id)
        } else if self.invasion_monster_rules.contains_key(&e.monster_template_id) {
            Some(e.monster_template_id)
        } else if self.invasion_monster_rules.contains_key(&0) {
            Some(0)
        } else {
            None
        };
        let hit = if let Some(rk) = rule_key {
            let pat = &self.invasion_monster_rules[&rk];
            if pat.is_empty() {
                true
            } else {
                let mut counts = self.invasion_spawn_counts.lock().unwrap();
                let idx = *counts.get(&rk).unwrap_or(&0);
                counts.insert(rk, idx + 1);
                pat[idx % pat.len()]
            }
        } else {
            false
        };
        self.invasion_target_cache
            .lock()
            .unwrap()
            .insert(entity_id.to_string(), hit);
        hit
    }
    fn has_target_lock_hp(&self, entity_id: &str, lock_key: &str) -> bool {
        let Some(e) = self.get_entity(entity_id) else {
            return false;
        };
        if !e.locked_hp_thresholds.is_empty() {
            if lock_key.is_empty() || e.locked_hp_thresholds.contains_key(lock_key) {
                return true;
            }
        }
        lock_key.is_empty() && e.hp_lock_ratio > 0.0
    }
    fn min_locked_hp_floor(&self, entity_id: &str) -> f64 {
        self.get_entity(entity_id)
            .map(|e| e.min_locked_hp_floor())
            .unwrap_or(0.0)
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
                                "SPHitRatio": {"FixedValue": {"Value": 30.0}}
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
        world.invasion_monster_params = vec![1.5, 2.5];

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
            .lock()
            .unwrap()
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
        assert_eq!(world.pending_inserts.len(), 1);
        assert_eq!(world.pending_inserts[0].ability_name, "Ab_FollowUp");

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
}
