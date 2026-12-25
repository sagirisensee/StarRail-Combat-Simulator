//! Official ConfigAbility Modifier Host Engine & Priority Event Dispatcher (Phase 2).
//!
//! 1-to-1 parity with `simulator/vm/modifier_engine.py`:
//! - All 12 official `StackingType` strategies
//! - `*Convert` property isolation (prevents secondary stat conversion self-loops)
//! - Single-ledger `(flat_sum, pct_sum)` cached stat aggregation plugging into `StatusManager::calculate_stat`
//! - Priority-ascending (`-92 -> -80 -> 0 -> +100`) `_CallbackList` dispatch with exact `OnAfterAttack` & `OnEnterBattle` tie-breaking
//! - Cascade removal of `SubModifierList` halos and `DependencyOnRemove` dependents
//! - `LifeStepMoment` decay (`TurnEnd` / `ModifierPhase1End`) with same-turn self-skip

use crate::status::{ModifierOp, StatType, StatusCategory};
use crate::vm::ir::{CompiledAbilityBundle, ModifierDef, StackingType, ValueBindSpec, ValueBindType};
use rustc_hash::{FxHashMap, FxHashSet};

/// Maps official property name -> `(StatType, ModifierOp, is_convert)`.
pub fn property_to_stat(prop_name: &str) -> Option<(StatType, ModifierOp, bool)> {
    match prop_name {
        "MaxHP" | "HPDelta" => Some((StatType::MaxHpPercent, ModifierOp::Add, false)),
        "HPAddedRatio" => Some((StatType::MaxHpPercent, ModifierOp::Percent, false)),
        "HPConvert" => Some((StatType::MaxHpPercent, ModifierOp::Add, true)),
        "Speed" | "SpeedDelta" => Some((StatType::Speed, ModifierOp::Add, false)),
        "SpeedAddedRatio" => Some((StatType::Speed, ModifierOp::Percent, false)),
        "SpeedConvert" => Some((StatType::Speed, ModifierOp::Add, true)),
        "CriticalChanceBase" => Some((StatType::CritRate, ModifierOp::Add, false)),
        "CriticalDamageBase" => Some((StatType::CritDmg, ModifierOp::Add, false)),
        "CriticalDamageConvert" => Some((StatType::CritDmg, ModifierOp::Add, true)),
        "AllDamageTypeAddedRatio" => Some((StatType::DmgBoost, ModifierOp::Add, false)),
        "AllDamageTypeTakenRatio" => Some((StatType::Vulnerability, ModifierOp::Add, false)),
        "AllDamageTypePenetrate" => Some((StatType::ResPen, ModifierOp::Add, false)),
        "HealRatioBase" => Some((StatType::OutgoingHealing, ModifierOp::Add, false)),
        "HealRatioConvert" => Some((StatType::OutgoingHealing, ModifierOp::Add, true)),
        "StatusResistanceBase" | "StatusResistance" => {
            Some((StatType::EffectRes, ModifierOp::Add, false))
        }
        "StatusProbabilityBase" | "StatusProbability" => {
            Some((StatType::Ehr, ModifierOp::Add, false))
        }
        "StatusProbabilityConvert" => Some((StatType::Ehr, ModifierOp::Add, true)),
        "AttackAddedRatio" => Some((StatType::AtkPercent, ModifierOp::Percent, false)),
        "AttackDelta" => Some((StatType::AtkBase, ModifierOp::Add, false)),
        "AttackConvert" => Some((StatType::AtkBase, ModifierOp::Add, true)),
        "DefenceAddedRatio" => Some((StatType::DefPercent, ModifierOp::Percent, false)),
        "DefenceDelta" => Some((StatType::Def, ModifierOp::Add, false)),
        "BreakDamageAddedRatio" | "BreakDamageAddedRatioBase" => {
            Some((StatType::BreakEffect, ModifierOp::Add, false))
        }
        "BreakDamageAddedRatioConvert" => Some((StatType::BreakEffect, ModifierOp::Add, true)),
        "StanceBreakAddedRatio" => Some((StatType::BreakEfficiency, ModifierOp::Add, false)),
        "SPRatioBase" => Some((StatType::Err, ModifierOp::Add, false)),
        "AggroAddedRatio" => Some((StatType::Aggro, ModifierOp::Percent, false)),
        "FatigueRatio" => Some((StatType::Fatigue, ModifierOp::Add, false)),
        "ElationDamageAddedRatio" | "ElationDamageAddedRatioBase" => {
            Some((StatType::Elation, ModifierOp::Add, false))
        }
        "ElationDamageAddedRatioConvert" => Some((StatType::Elation, ModifierOp::Add, true)),
        "ElationDamageExtraAddedRatio" => Some((StatType::ElationExtra, ModifierOp::Add, false)),
        _ => None,
    }
}

/// Maps `*Convert` property -> base property name.
pub fn convert_property_pair(prop_name: &str) -> Option<&'static str> {
    match prop_name {
        "SpeedConvert" => Some("Speed"),
        "CriticalDamageConvert" => Some("CriticalDamageBase"),
        "HPConvert" => Some("MaxHP"),
        "HealRatioConvert" => Some("HealRatioBase"),
        "BreakDamageAddedRatioConvert" => Some("BreakDamageAddedRatioBase"),
        "ElationDamageAddedRatioConvert" => Some("ElationDamageAddedRatioBase"),
        "AttackConvert" => Some("Attack"),
        "StatusProbabilityConvert" => Some("StatusProbabilityBase"),
        _ => None,
    }
}

pub fn element_resistance_delta_prop(prop_name: &str) -> Option<&'static str> {
    match prop_name {
        "PhysicalResistanceDelta" => Some("Physical"),
        "FireResistanceDelta" => Some("Fire"),
        "IceResistanceDelta" => Some("Ice"),
        "ThunderResistanceDelta" => Some("Lightning"),
        "WindResistanceDelta" => Some("Wind"),
        "QuantumResistanceDelta" => Some("Quantum"),
        "ImaginaryResistanceDelta" => Some("Imaginary"),
        _ => None,
    }
}

pub fn element_penetrate_prop(element: &str) -> Option<&'static str> {
    match element.trim().to_ascii_lowercase().as_str() {
        "physical" | "物理" => Some("PhysicalPenetrate"),
        "fire" | "火" => Some("FirePenetrate"),
        "ice" | "冰" => Some("IcePenetrate"),
        "lightning" | "thunder" | "雷" => Some("ThunderPenetrate"),
        "wind" | "风" => Some("WindPenetrate"),
        "quantum" | "量子" => Some("QuantumPenetrate"),
        "imaginary" | "虚数" => Some("ImaginaryPenetrate"),
        _ => None,
    }
}

#[inline]
pub fn is_max_hp_affecting_prop(prop_name: &str) -> bool {
    matches!(
        prop_name,
        "MaxHP" | "HPDelta" | "HPAddedRatio" | "HPConvert"
    )
}

#[inline]
fn canonical_stat_bucket(stat_type: StatType) -> StatType {
    if stat_type.is_atk() {
        StatType::Atk
    } else if stat_type.is_def() {
        StatType::Def
    } else {
        stat_type
    }
}

/// Returns `true` if `prop_name` participates in `compute_stat_table_into`.
#[inline]
fn is_stat_affecting_prop(prop_name: &str) -> bool {
    property_to_stat(prop_name).is_some() || prop_name == "DefenceAddedRatio"
}

/// Returns `true` if `prop_name` can affect `TargetEntityView` fields (`speed` or `max_hp`).
#[inline]
pub fn is_view_stat_prop(prop_name: &str) -> bool {
    matches!(
        prop_name,
        "MaxHP"
            | "HPDelta"
            | "HPAddedRatio"
            | "HPConvert"
            | "Speed"
            | "SpeedDelta"
            | "SpeedAddedRatio"
            | "SpeedConvert"
            | "BaseSpeed"
            | "BaseHP"
    )
}

/// Bitmask for common behavior flags, enabling single-instruction bit tests in `has_behavior_flag`.
/// Any flag returning `0` falls back seamlessly to `owner_flag_counts`.
#[inline]
pub fn behavior_flag_bit(flag: &str) -> u32 {
    match flag {
        "MuteSpeed" => 1 << 0,
        "DisableAction" => 1 << 1,
        "STAT_CTRL" => 1 << 2,
        "STAT_DEBUFF" => 1 << 3,
        "Deathrattle" => 1 << 4,
        "BlockDamage" => 1 << 5,
        "BlockDamageExcludeDot" => 1 << 6,
        "Endurance" => 1 << 7,
        "EnduranceLogicOnly" => 1 << 8,
        "ImmuneDebuff" => 1 << 9,
        "DisableHealHP" => 1 << 10,
        "DisableBPSkill" => 1 << 11,
        "ForceStanceDamage" => 1 << 12,
        "KeepAllModifierOnDeathRattle" => 1 << 13,
        "KeepOnDeathrattle" => 1 << 14,
        "RedStance" => 1 << 15,
        "MuteBreak" => 1 << 16,
        "SingleBlock" => 1 << 17,
        "Stun" => 1 << 18,
        "Freeze" => 1 << 19,
        "Entanglement" => 1 << 20,
        "Imprisonment" => 1 << 21,
        "Control" => 1 << 22,
        "CannotAction" => 1 << 23,
        "Dead" => 1 << 24,
        "Limbo" => 1 << 25,
        "RemoveWhenCasterDead" => 1 << 26,
        "STAT_CONFINE" => 1 << 27,
        "STAT_CTRL_FROZEN" => 1 << 28,
        "STAT_CTRL_ENTANGLE" => 1 << 29,
        "STAT_CTRL_IMPRISON" => 1 << 30,
        "STAT_ENTANGLE" => 1 << 31,
        _ => 0,
    }
}

const STAT_TYPE_COUNT: usize = 25;
const STAT_CACHE_SLOTS: usize = 16;

#[inline]
fn stat_cache_slot(
    exclude_transfers: bool,
    category: Option<StatusCategory>,
    is_enemy: bool,
) -> usize {
    let cat = match category {
        None => 0,
        Some(StatusCategory::Buff) => 1,
        Some(StatusCategory::Debuff) => 2,
        Some(StatusCategory::Other) => 3,
    };
    (exclude_transfers as usize) | ((is_enemy as usize) << 1) | (cat << 2)
}

#[derive(Debug, Clone)]
struct OwnerStatCache {
    valid_mask: u16,
    slot_idx: [u8; STAT_CACHE_SLOTS],
    tables: Vec<[(f64, f64); STAT_TYPE_COUNT]>,
}

impl Default for OwnerStatCache {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            slot_idx: [u8::MAX; STAT_CACHE_SLOTS],
            tables: Vec::new(),
        }
    }
}

#[inline]
fn accumulate_stat_entry(
    out: &mut [(f64, f64); STAT_TYPE_COUNT],
    mod_stat: StatType,
    mod_op: ModifierOp,
    mod_val: f64,
) {
    let bucket = canonical_stat_bucket(mod_stat);
    let entry = &mut out[bucket as usize];
    if bucket == StatType::Atk {
        match mod_op {
            ModifierOp::Add => {
                if mod_stat == StatType::AtkBase {
                    entry.0 += mod_val;
                } else {
                    entry.1 += mod_val;
                }
            }
            ModifierOp::Percent => entry.1 += mod_val,
        }
    } else if bucket == StatType::MaxHpPercent {
        match mod_op {
            ModifierOp::Percent => entry.1 += mod_val,
            ModifierOp::Add => {
                if mod_val > 1.0 {
                    entry.0 += mod_val;
                } else {
                    entry.1 += mod_val;
                }
            }
        }
    } else {
        match mod_op {
            ModifierOp::Add => entry.0 += mod_val,
            ModifierOp::Percent => entry.1 += mod_val,
        }
    }
}

fn compute_stat_table_into(
    out: &mut [(f64, f64); STAT_TYPE_COUNT],
    uids: &[u64],
    by_uid: &ModifierMap,
    deferred_prev_props_by_uid: &FxHashMap<u64, FxHashMap<String, f64>>,
    reinit_zero_props_by_owner: &FxHashMap<String, FxHashSet<String>>,
    entity_name: &str,
    exclude_transfers: bool,
    category: Option<StatusCategory>,
    is_enemy: bool,
) {
    *out = [(0.0, 0.0); STAT_TYPE_COUNT];
    if uids.is_empty() {
        return;
    }
    let zero_props = if reinit_zero_props_by_owner.is_empty() {
        None
    } else {
        reinit_zero_props_by_owner.get(entity_name)
    };
    let check_deferred = !deferred_prev_props_by_uid.is_empty();
    let needs_filter = exclude_transfers || category.is_some();

    if !needs_filter {
        for &uid in uids {
            let Some(m) = by_uid.get(&uid) else {
                continue;
            };
            if m.stats_detached || m.destroyed {
                continue;
            }
            let props = if check_deferred {
                deferred_prev_props_by_uid
                    .get(&uid)
                    .unwrap_or(&m.properties)
            } else {
                &m.properties
            };
            if props.is_empty() {
                continue;
            }
            for (prop_name, &fval) in props {
                if fval.abs() < 1e-12 {
                    continue;
                }
                if zero_props.is_some_and(|zp| zp.contains(prop_name)) {
                    continue;
                }
                if is_enemy && prop_name == "DefenceAddedRatio" {
                    accumulate_stat_entry(out, StatType::DefShred, ModifierOp::Add, -fval);
                    continue;
                }
                let Some((st, op, _is_conv)) = property_to_stat(prop_name) else {
                    continue;
                };
                accumulate_stat_entry(out, st, op, fval);
            }
        }
        return;
    }

    let mut overflow: Vec<(StatType, ModifierOp, f64)> = Vec::new();
    for &uid in uids {
        let Some(m) = by_uid.get(&uid) else {
            continue;
        };
        if m.stats_detached || m.destroyed {
            continue;
        }
        let props = if check_deferred {
            deferred_prev_props_by_uid
                .get(&uid)
                .unwrap_or(&m.properties)
        } else {
            &m.properties
        };
        if props.is_empty() {
            continue;
        }

        let mut stack_buf = [(StatType::Speed, ModifierOp::Add, 0.0f64); 8];
        let mut stack_len = 0usize;
        overflow.clear();
        let mut has_convert = false;
        let mut has_vuln = false;
        let mut has_def_debuff = false;

        for (prop_name, &fval) in props {
            if fval.abs() < 1e-12 {
                continue;
            }
            if zero_props.is_some_and(|zp| zp.contains(prop_name)) {
                continue;
            }
            let mapped_item = if is_enemy && prop_name == "DefenceAddedRatio" {
                if category == Some(StatusCategory::Buff) {
                    continue;
                }
                if fval < 0.0 {
                    has_def_debuff = true;
                }
                (StatType::DefShred, ModifierOp::Add, -fval)
            } else {
                let Some((st, op, is_conv)) = property_to_stat(prop_name) else {
                    continue;
                };
                if is_conv {
                    has_convert = true;
                }
                if st == StatType::Vulnerability && fval > 0.0 {
                    has_vuln = true;
                }
                (st, op, fval)
            };
            if stack_len < stack_buf.len() {
                stack_buf[stack_len] = mapped_item;
                stack_len += 1;
            } else {
                overflow.push(mapped_item);
            }
        }

        if stack_len == 0 {
            continue;
        }
        if has_convert && exclude_transfers {
            continue;
        }
        if let Some(req_cat) = category {
            let mod_cat = if m.status_type == "Debuff"
                || (!m.behavior_flags.is_empty() && m.behavior_flags.contains("STAT_DEBUFF"))
                || has_vuln
                || has_def_debuff
            {
                StatusCategory::Debuff
            } else {
                StatusCategory::Buff
            };
            if mod_cat != req_cat {
                continue;
            }
        }

        for &(mod_stat, mod_op, mod_val) in &stack_buf[..stack_len] {
            accumulate_stat_entry(out, mod_stat, mod_op, mod_val);
        }
        for &(mod_stat, mod_op, mod_val) in &overflow {
            accumulate_stat_entry(out, mod_stat, mod_op, mod_val);
        }
    }
}

#[derive(Debug, Clone)]
pub struct CasterSnapshot {
    pub caster_id: String,
    pub level: i32,
    pub is_enemy: bool,
    pub element: String,
    pub base_elem_dmg_boost: f64,
    pub use_snapshot_entity: bool,
    pub atk: f64,
    pub base_atk: f64,
    pub max_hp: f64,
    pub base_hp: f64,
    pub current_hp: f64,
    pub def: f64,
    pub base_def: f64,
    pub speed: f64,
    pub base_speed: f64,
    pub crit_rate: f64,
    pub crit_dmg: f64,
    pub dmg_boost: f64,
    pub res_pen: f64,
    pub def_ignore: f64,
    pub break_effect: f64,
    pub elation: f64,
    pub elation_extra: f64,
}

impl CasterSnapshot {
    pub fn read_property(&self, prop: &str) -> Option<f64> {
        match prop {
            "Attack" => Some(self.atk),
            "BaseAttack" => Some(self.base_atk),
            "MaxHP" => Some(self.max_hp),
            "BaseHP" => Some(self.base_hp),
            "CurrentHP" => Some(self.current_hp),
            "HPRatio" => Some(if self.max_hp > 0.0 {
                (self.current_hp / self.max_hp).clamp(0.0, 1.0)
            } else {
                0.0
            }),
            "Defence" => Some(self.def),
            "BaseDefence" => Some(self.base_def),
            "Speed" => Some(self.speed),
            "BaseSpeed" => Some(self.base_speed),
            "CriticalChanceBase" => Some(self.crit_rate),
            "CriticalDamageBase" => Some(self.crit_dmg),
            "BreakDamageAddedRatio" | "BreakDamageAddedRatioBase" => Some(self.break_effect),
            "AllDamageTypeAddedRatio" => Some(self.dmg_boost),
            "ElationDamageAddedRatio" | "ElationDamageAddedRatioBase" => Some(self.elation),
            "ElationDamageExtraAddedRatio" => Some(self.elation_extra),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VmModifierInstance {
    pub uid: u64,
    pub spawn_order: u64,
    pub def_id: u32,
    pub owner_slot: u16,
    pub name: String,
    pub caster_id: String,
    pub owner_id: String,
    pub ability_name: String,
    pub reference_mod_name: String,
    pub layer: i32,
    pub max_layer: i32,
    pub life_time: Option<f64>,
    pub life_step_moment: String,
    pub stacking: StackingType,
    pub status_type: String,
    pub behavior_flags: FxHashSet<String>,
    pub dynamic_values: FxHashMap<i32, f64>,
    pub properties: FxHashMap<String, f64>,
    pub convert_properties: FxHashMap<String, f64>,
    pub custom_strings: FxHashMap<String, String>,
    pub value_binds: Vec<ValueBindSpec>,
    pub dependency_on_remove: Option<String>,
    pub sub_modifier_links: Vec<(String, String, u64)>,
    pub is_halo: bool,
    pub halo_parent_uid: Option<u64>,
    pub range_states: FxHashMap<(u8, usize, usize), bool>,
    pub shield_value: f64,
    pub shield_max: f64,
    pub team_block_rate: f64,
    pub team_block_max: f64,
    pub team_block_cur: f64,
    pub team_block_predicate: Option<serde_json::Value>,
    pub single_block_max: f64,
    pub single_block_cur: f64,
    pub saved_toughness_dmg_reduction: Option<f64>,
    pub attached_departed: bool,
    pub attached_departed_targets: FxHashSet<String>,
    pub attached_unselectable: bool,
    pub attached_unselectable_targets: FxHashSet<String>,
    pub attached_unselectable_team_entries: Vec<(String, String)>,
    pub enabled_negative_hp: bool,
    pub enabled_negative_hp_targets: FxHashSet<String>,
    pub applied_lock_action_delay: bool,
    pub stacked_weaknesses: FxHashMap<String, Vec<(String, Vec<String>)>>,
    pub weak_resistance_deltas: FxHashMap<String, Vec<(String, String, f64)>>,
    pub stacked_status_resistance: FxHashMap<String, Vec<(String, f64)>>,
    pub disabled_skill_types: FxHashSet<String>,
    pub allowed_insert_custom_tags: FxHashSet<String>,
    pub attached_crazy_ai_behaviors: FxHashMap<String, Vec<(String, Vec<String>)>>,
    pub attached_blocked_commands: FxHashMap<String, FxHashSet<String>>,
    pub stacked_red_stance: (f64, i32),
    pub destroyed: bool,
    pub stats_detached: bool,
    pub caster_snapshot: Option<CasterSnapshot>,
}

impl VmModifierInstance {
    pub fn resolve_bound_value(&self, hash_val: i32) -> Option<f64> {
        for vb in &self.value_binds {
            if vb.hash == hash_val {
                return Some(match vb.bind_type {
                    ValueBindType::Layer => self.layer as f64,
                    ValueBindType::MaxLayer => self.max_layer as f64,
                    ValueBindType::LifeTime => self.life_time.unwrap_or(0.0),
                });
            }
        }
        None
    }

    pub fn read_value(&self, value_type: &str) -> f64 {
        match value_type {
            "Layer" | "Count" => self.layer as f64,
            "MaxLayer" => self.max_layer as f64,
            "LifeTime" => self.life_time.unwrap_or(0.0),
            "CurrentShield" => self.shield_value,
            "MaxShield" => self.shield_max,
            _ => 0.0,
        }
    }
}

/// Parameters for `ModifierEngine::add_modifier`.
#[derive(Debug, Default)]
pub struct AddModifierParams<'a> {
    pub owner_id: &'a str,
    pub caster_id: &'a str,
    pub mod_name: &'a str,
    pub ability_name: &'a str,
    pub reference_mod_name: &'a str,
    pub life_time: Option<f64>,
    pub count: Option<i32>,
    pub max_layer: Option<i32>,
    pub halo_parent_uid: Option<u64>,
    pub resolved_dynamics: FxHashMap<i32, f64>,
    pub custom_strings: FxHashMap<String, String>,
    pub is_layer_add: bool,
    pub current_turn_entity: Option<&'a str>,
    pub current_turn_id: i64,
}

/// Result of `ModifierEngine::add_modifier`.
#[derive(Debug, Clone)]
pub struct AddModifierOutcome {
    pub uid: u64,
    pub is_new: bool,
    pub replaced_existing: bool,
    /// True when `Unique` / `EntityUnique` / `RetainGlobalLatestUnique` hit an existing instance
    /// and returned early without refreshing, stacking, or firing callbacks.
    pub skipped_unique: bool,
    /// True when `ReplaceByCaster` re-applies a single-layer non-MaxHP modifier that already had
    /// properties (1-to-1 with `modifier_engine.py::add_modifier::is_transient_replace_dip`).
    pub is_transient_replace_dip: bool,
}

/// Zero-allocation callback entry returned by `collect_event_callbacks_compact`,
/// already sorted in official execution order. Carries pre-cloned `Arc` task slices
/// so `dispatch_event_ex` skips redundant modifier-definition & callback-list lookups.
#[derive(Debug, Clone)]
pub struct CompactCallbackRef {
    pub priority: i32,
    pub spawn_order: u64,
    pub cb_idx: usize,
    pub mod_uid: u64,
    pub compiled_tasks: std::sync::Arc<[crate::vm::ir::CompiledTask]>,
    pub raw_tasks: Option<std::sync::Arc<[serde_json::Value]>>,
}

/// Zero-heap-allocation container for the common 0- and 1-listener cases.
#[derive(Debug, Clone)]
pub enum CompactCallbackList {
    Empty,
    One(CompactCallbackRef),
    Many(Vec<CompactCallbackRef>),
}

impl CompactCallbackList {
    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(v) => v.len(),
        }
    }

    #[inline]
    pub fn iter(&self) -> std::slice::Iter<'_, CompactCallbackRef> {
        match self {
            Self::Empty => [].iter(),
            Self::One(item) => std::slice::from_ref(item).iter(),
            Self::Many(v) => v.iter(),
        }
    }
}

pub enum CompactCallbackIntoIter {
    Empty,
    One(Option<CompactCallbackRef>),
    Many(std::vec::IntoIter<CompactCallbackRef>),
}

impl Iterator for CompactCallbackIntoIter {
    type Item = CompactCallbackRef;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(slot) => slot.take(),
            Self::Many(it) => it.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match self {
            Self::Empty => 0,
            Self::One(Some(_)) => 1,
            Self::One(None) => 0,
            Self::Many(it) => it.len(),
        };
        (len, Some(len))
    }
}

impl IntoIterator for CompactCallbackList {
    type Item = CompactCallbackRef;
    type IntoIter = CompactCallbackIntoIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Empty => CompactCallbackIntoIter::Empty,
            Self::One(item) => CompactCallbackIntoIter::One(Some(item)),
            Self::Many(v) => CompactCallbackIntoIter::Many(v.into_iter()),
        }
    }
}

/// A single scheduled callback entry returned by `collect_event_callbacks`, already sorted
/// in official execution order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchedCallbackRef {
    pub priority: i32,
    pub spawn_order: u64,
    pub cb_idx: usize,
    pub mod_uid: u64,
    pub mod_name: String,
    pub owner_id: String,
    pub ability_name: String,
}

/// Compact sparse-set map keyed by dense monotonic `uid: u64` for zero-hash O(1) modifier lookups
/// and cache-friendly contiguous iteration over live instances.
#[derive(Debug, Default, Clone)]
pub struct ModifierMap {
    dense: Vec<VmModifierInstance>,
    uid_to_slot: Vec<u32>,
}

impl ModifierMap {
    #[inline]
    pub fn get(&self, uid: &u64) -> Option<&VmModifierInstance> {
        let idx = *self.uid_to_slot.get(*uid as usize)?;
        if idx == u32::MAX {
            None
        } else {
            self.dense.get(idx as usize)
        }
    }

    #[inline]
    pub fn get_mut(&mut self, uid: &u64) -> Option<&mut VmModifierInstance> {
        let idx = *self.uid_to_slot.get(*uid as usize)?;
        if idx == u32::MAX {
            None
        } else {
            self.dense.get_mut(idx as usize)
        }
    }

    #[inline]
    pub fn contains_key(&self, uid: &u64) -> bool {
        self.uid_to_slot
            .get(*uid as usize)
            .is_some_and(|&idx| idx != u32::MAX)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.dense.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.dense.is_empty()
    }

    #[inline]
    pub fn values(&self) -> std::slice::Iter<'_, VmModifierInstance> {
        self.dense.iter()
    }

    #[inline]
    pub fn values_mut(&mut self) -> std::slice::IterMut<'_, VmModifierInstance> {
        self.dense.iter_mut()
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&u64, &VmModifierInstance)> {
        self.dense.iter().map(|m| (&m.uid, m))
    }

    #[inline]
    pub fn keys(&self) -> impl Iterator<Item = &u64> {
        self.dense.iter().map(|m| &m.uid)
    }

    pub fn insert(&mut self, uid: u64, inst: VmModifierInstance) -> Option<VmModifierInstance> {
        let u = uid as usize;
        if u >= self.uid_to_slot.len() {
            self.uid_to_slot.resize(u + 1, u32::MAX);
        }
        let existing = self.uid_to_slot[u];
        if existing != u32::MAX {
            return Some(std::mem::replace(&mut self.dense[existing as usize], inst));
        }
        let slot = self.dense.len() as u32;
        self.dense.push(inst);
        self.uid_to_slot[u] = slot;
        None
    }

    pub fn remove(&mut self, uid: &u64) -> Option<VmModifierInstance> {
        let u = *uid as usize;
        let slot = *self.uid_to_slot.get(u)?;
        if slot == u32::MAX {
            return None;
        }
        self.uid_to_slot[u] = u32::MAX;
        let removed = self.dense.swap_remove(slot as usize);
        if let Some(moved) = self.dense.get(slot as usize) {
            self.uid_to_slot[moved.uid as usize] = slot;
        }
        Some(removed)
    }

    pub fn clear(&mut self) {
        self.dense.clear();
        self.uid_to_slot.clear();
    }
}

#[derive(Debug, Default, Clone)]
pub struct ModifierEngine {
    next_uid: u64,
    next_order: u64,
    pub by_uid: ModifierMap,
    owner_to_id: FxHashMap<String, u16>,
    by_owner: Vec<Vec<u64>>,
    by_owner_name: FxHashMap<String, FxHashMap<String, Vec<u64>>>,
    by_event_hot: [Vec<u64>; crate::vm::ir::HOT_EVENT_COUNT],
    by_event_owner_hot: [FxHashMap<u16, Vec<u64>>; crate::vm::ir::HOT_EVENT_COUNT],
    by_event: FxHashMap<String, Vec<u64>>,
    by_event_owner: FxHashMap<String, FxHashMap<String, Vec<u64>>>,
    stat_cache_by_owner: Vec<OwnerStatCache>,
    pub stat_epoch: u64,
    pub entity_stat_epoch: u64,
    pub view_stat_epoch: u64,
    owner_stat_epochs: Vec<u64>,
    global_stat_epoch: u64,
    reinit_zero_props_by_owner: FxHashMap<String, FxHashSet<String>>,
    deferred_prev_props_by_uid: FxHashMap<u64, FxHashMap<String, f64>>,
    skip_turn_end_uids: FxHashSet<u64>,
    turn_end_ticked_turn_key: Option<(String, i64)>,
    pub one_more_per_turn_owners: FxHashSet<String>,
    pub active_hit_order_cutoff: Option<u64>,
    apc_watcher_uids: Vec<u64>,
    apc_watcher_by_owner: FxHashMap<String, Vec<u64>>,
    dvc_watcher_uids: Vec<u64>,
    dvc_watcher_by_key: FxHashMap<i32, Vec<u64>>,
    epc_watcher_uids: Vec<u64>,
    owner_flag_bits: Vec<u32>,
    owner_flag_counts: FxHashMap<String, FxHashMap<String, u32>>,
    owner_flags_dirty: FxHashSet<String>,
    pub team_block_count: usize,
    pub team_block_uids: Vec<u64>,
    owner_prop_uids: Vec<Vec<u64>>,
    bind_value_deltas: Vec<ModifierBindValueDelta>,
}

#[derive(Debug, Clone)]
pub struct ModifierBindValueDelta {
    pub owner_id: String,
    pub unique_key: String,
    pub target_behavior_flags: Vec<String>,
    pub life_time_delta: f64,
    pub source_modifier_uid: Option<u64>,
}

impl ModifierEngine {
    pub fn set_bind_value_delta(&mut self, delta: ModifierBindValueDelta) {
        if !delta.unique_key.is_empty() {
            if let Some(existing) = self
                .bind_value_deltas
                .iter_mut()
                .find(|d| d.unique_key == delta.unique_key && d.owner_id == delta.owner_id)
            {
                *existing = delta;
                return;
            }
        }
        self.bind_value_deltas.push(delta);
    }

    pub fn bind_value_life_time_delta(
        &self,
        owner_id: &str,
        behavior_flags: &FxHashSet<String>,
    ) -> f64 {
        let mut total = 0.0;
        for d in &self.bind_value_deltas {
            if (d.owner_id == owner_id || d.owner_id == "__LEVEL__")
                && d.target_behavior_flags
                    .iter()
                    .any(|f| behavior_flags.contains(f))
            {
                total += d.life_time_delta;
            }
        }
        total
    }
    pub fn new() -> Self {
        Self {
            next_uid: 1,
            next_order: 1,
            ..Default::default()
        }
    }

    #[inline]
    pub fn record_team_block_uid(&mut self, uid: u64) {
        if !self.team_block_uids.contains(&uid) {
            self.team_block_uids.push(uid);
            self.team_block_count = self.team_block_uids.len();
        }
    }

    #[inline]
    pub fn remove_team_block_uid(&mut self, uid: u64) {
        if let Some(pos) = self.team_block_uids.iter().position(|&u| u == uid) {
            self.team_block_uids.swap_remove(pos);
            self.team_block_count = self.team_block_uids.len();
        }
    }

    #[inline]
    pub fn get_owner_id(&self, owner_id: &str) -> Option<u16> {
        self.owner_to_id.get(owner_id).copied()
    }

    #[inline]
    fn intern_owner_id(&mut self, owner_id: &str) -> u16 {
        if let Some(&id) = self.owner_to_id.get(owner_id) {
            return id;
        }
        let id = self.by_owner.len();
        debug_assert!(id < u16::MAX as usize, "too many interned modifier owners");
        let id_u16 = id as u16;
        self.by_owner.push(Vec::new());
        self.stat_cache_by_owner.push(OwnerStatCache::default());
        self.owner_stat_epochs.push(0);
        self.owner_flag_bits.push(0);
        self.owner_prop_uids.push(Vec::new());
        self.owner_to_id.insert(owner_id.to_string(), id_u16);
        id_u16
    }

    #[inline]
    pub fn take_owner_modifier_uids(&mut self, owner_id: &str) -> Vec<u64> {
        match self.owner_to_id.get(owner_id).copied() {
            Some(slot) => std::mem::take(&mut self.by_owner[slot as usize]),
            None => Vec::new(),
        }
    }

    #[inline]
    fn mark_uid_has_props(&mut self, owner_id: &str, uid: u64) {
        if owner_id.is_empty() {
            return;
        }
        let slot = self.intern_owner_id(owner_id) as usize;
        let list = &mut self.owner_prop_uids[slot];
        if !list.contains(&uid) {
            list.push(uid);
        }
    }

    #[inline]
    fn unmark_uid_has_props(&mut self, owner_id: &str, uid: u64) {
        let Some(slot) = self.get_owner_id(owner_id) else {
            return;
        };
        let list = &mut self.owner_prop_uids[slot as usize];
        if let Some(pos) = list.iter().position(|&u| u == uid) {
            list.swap_remove(pos);
        }
    }

    #[inline]
    pub fn owner_prop_uids_slice(&self, entity_id: &str) -> &[u64] {
        match self.get_owner_id(entity_id) {
            Some(slot) => self.owner_prop_uids[slot as usize].as_slice(),
            None => &[],
        }
    }

    #[inline]
    pub fn next_uid_snapshot(&self) -> u64 {
        self.next_uid
    }

    #[inline]
    pub fn next_order_snapshot(&self) -> u64 {
        self.next_order
    }

    #[inline]
    fn flush_owner_flags_if_dirty(&mut self, owner_id: &str) {
        if !self.owner_flags_dirty.is_empty() && self.owner_flags_dirty.remove(owner_id) {
            self.rebuild_owner_flag_counts(owner_id);
        }
    }

    #[inline]
    fn push_uid_unique(v: &mut Vec<u64>, uid: u64) {
        if !v.contains(&uid) {
            v.push(uid);
        }
    }

    #[inline]
    fn remove_uid(v: &mut Vec<u64>, uid: u64) {
        if let Some(pos) = v.iter().position(|&u| u == uid) {
            v.swap_remove(pos);
        }
    }

    #[inline]
    fn register_event_uid(&mut self, ev_name: &str, owner_id: &str, owner_slot: u16, uid: u64) {
        if let Some(hi) = crate::vm::ir::hot_event_index(ev_name) {
            Self::push_uid_unique(&mut self.by_event_hot[hi], uid);
            let slot = if owner_slot != u16::MAX {
                owner_slot
            } else {
                self.intern_owner_id(owner_id)
            };
            if let Some(v) = self.by_event_owner_hot[hi].get_mut(&slot) {
                Self::push_uid_unique(v, uid);
            } else {
                self.by_event_owner_hot[hi].insert(slot, vec![uid]);
            }
        } else {
            if let Some(v) = self.by_event.get_mut(ev_name) {
                Self::push_uid_unique(v, uid);
            } else {
                self.by_event.insert(ev_name.to_string(), vec![uid]);
            }
            if let Some(by_own) = self.by_event_owner.get_mut(ev_name) {
                if let Some(v) = by_own.get_mut(owner_id) {
                    Self::push_uid_unique(v, uid);
                } else {
                    by_own.insert(owner_id.to_string(), vec![uid]);
                }
            } else {
                let mut by_own = FxHashMap::default();
                by_own.insert(owner_id.to_string(), vec![uid]);
                self.by_event_owner.insert(ev_name.to_string(), by_own);
            }
        }
    }

    #[inline]
    fn unregister_event_uid(&mut self, ev_name: &str, owner_id: &str, owner_slot: u16, uid: u64) {
        if let Some(hi) = crate::vm::ir::hot_event_index(ev_name) {
            Self::remove_uid(&mut self.by_event_hot[hi], uid);
            let slot_opt = if owner_slot != u16::MAX {
                Some(owner_slot)
            } else {
                self.get_owner_id(owner_id)
            };
            if let Some(slot) = slot_opt {
                if let Some(ob) = self.by_event_owner_hot[hi].get_mut(&slot) {
                    Self::remove_uid(ob, uid);
                    if ob.is_empty() {
                        self.by_event_owner_hot[hi].remove(&slot);
                    }
                }
            }
        } else {
            if let Some(b) = self.by_event.get_mut(ev_name) {
                Self::remove_uid(b, uid);
            }
            if let Some(by_own) = self.by_event_owner.get_mut(ev_name) {
                if let Some(ob) = by_own.get_mut(owner_id) {
                    Self::remove_uid(ob, uid);
                    if ob.is_empty() {
                        by_own.remove(owner_id);
                    }
                }
            }
        }
    }

    #[inline]
    fn event_bucket_slice(
        &self,
        event_name: &str,
        hot_ev: Option<usize>,
        owner_id: Option<&str>,
        is_owner_scoped: bool,
    ) -> Option<&[u64]> {
        if let Some(hi) = hot_ev {
            if is_owner_scoped {
                let slot = self.get_owner_id(owner_id.unwrap())?;
                self.by_event_owner_hot[hi]
                    .get(&slot)
                    .map(Vec::as_slice)
            } else {
                Some(self.by_event_hot[hi].as_slice())
            }
        } else if is_owner_scoped {
            self.by_event_owner
                .get(event_name)
                .and_then(|m| m.get(owner_id.unwrap()))
                .map(Vec::as_slice)
        } else {
            self.by_event.get(event_name).map(Vec::as_slice)
        }
    }

    #[inline]
    fn bump_stat_epoch_for_owner(&mut self, owner_id: &str) {
        self.stat_epoch = self.stat_epoch.wrapping_add(1);
        if owner_id.is_empty() {
            self.global_stat_epoch = self.stat_epoch;
            self.entity_stat_epoch = self.stat_epoch;
        } else {
            if !owner_id.starts_with("__") {
                self.entity_stat_epoch = self.stat_epoch;
            }
            let slot = self.intern_owner_id(owner_id) as usize;
            self.owner_stat_epochs[slot] = self.stat_epoch;
        }
    }

    #[inline]
    pub fn owner_stat_epoch(&self, owner_id: &str) -> u64 {
        let own_ep = match self.get_owner_id(owner_id) {
            Some(slot) => self.owner_stat_epochs[slot as usize],
            None => 0,
        };
        own_ep.max(self.global_stat_epoch)
    }

    #[inline]
    fn bump_view_stat_epoch(&mut self, owner_id: &str) {
        if owner_id.is_empty() || !owner_id.starts_with("__") {
            self.view_stat_epoch = self.view_stat_epoch.wrapping_add(1);
        }
    }

    pub fn invalidate_stat_cache(&mut self, owner_id: &str) {
        self.invalidate_stat_cache_ex(owner_id, true);
    }

    fn invalidate_stat_cache_ex(&mut self, owner_id: &str, affects_view: bool) {
        if !owner_id.is_empty() {
            let slot = self.intern_owner_id(owner_id) as usize;
            self.stat_cache_by_owner[slot].valid_mask = 0;
            self.stat_epoch = self.stat_epoch.wrapping_add(1);
            if !owner_id.starts_with("__") {
                self.entity_stat_epoch = self.stat_epoch;
            }
            self.owner_stat_epochs[slot] = self.stat_epoch;
        } else {
            self.bump_stat_epoch_for_owner(owner_id);
        }
        self.flush_owner_flags_if_dirty(owner_id);
        if affects_view {
            self.bump_view_stat_epoch(owner_id);
        }
    }

    fn rebuild_owner_flag_counts(&mut self, owner_id: &str) {
        self.bump_view_stat_epoch(owner_id);
        let mut counts: FxHashMap<String, u32> = FxHashMap::default();
        let mut bits: u32 = 0;
        let slot_opt = self.get_owner_id(owner_id);
        if let Some(slot) = slot_opt {
            for &uid in &self.by_owner[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if m.destroyed || m.behavior_flags.is_empty() {
                        continue;
                    }
                    for fl in &m.behavior_flags {
                        bits |= behavior_flag_bit(fl);
                        if let Some(c) = counts.get_mut(fl.as_str()) {
                            *c += 1;
                        } else {
                            counts.insert(fl.clone(), 1);
                        }
                    }
                }
            }
        }
        if counts.is_empty() {
            self.owner_flag_counts.remove(owner_id);
            if let Some(slot) = slot_opt {
                self.owner_flag_bits[slot as usize] = 0;
            }
        } else {
            if let Some(slot) = slot_opt {
                self.owner_flag_bits[slot as usize] = bits;
            }
            if let Some(c) = self.owner_flag_counts.get_mut(owner_id) {
                *c = counts;
            } else {
                self.owner_flag_counts.insert(owner_id.to_string(), counts);
            }
        }
    }

    fn add_owner_flags(&mut self, owner_id: &str, flags: &FxHashSet<String>) {
        if !self.owner_flags_dirty.is_empty() && self.owner_flags_dirty.remove(owner_id) {
            self.rebuild_owner_flag_counts(owner_id);
            return;
        }
        if flags.is_empty() {
            return;
        }
        let mut add_bits: u32 = 0;
        if let Some(counts) = self.owner_flag_counts.get_mut(owner_id) {
            for fl in flags {
                add_bits |= behavior_flag_bit(fl);
                if let Some(c) = counts.get_mut(fl.as_str()) {
                    *c += 1;
                } else {
                    counts.insert(fl.clone(), 1);
                }
            }
        } else {
            let mut counts: FxHashMap<String, u32> = FxHashMap::with_capacity_and_hasher(flags.len(), Default::default());
            for fl in flags {
                add_bits |= behavior_flag_bit(fl);
                counts.insert(fl.clone(), 1);
            }
            self.owner_flag_counts.insert(owner_id.to_string(), counts);
        }
        if add_bits != 0 {
            if (add_bits & 1) != 0 {
                self.bump_view_stat_epoch(owner_id);
            }
            let slot = self.intern_owner_id(owner_id) as usize;
            self.owner_flag_bits[slot] |= add_bits;
        }
    }

    fn remove_owner_flags(&mut self, owner_id: &str, flags: &FxHashSet<String>) {
        if !self.owner_flags_dirty.is_empty() && self.owner_flags_dirty.remove(owner_id) {
            self.rebuild_owner_flag_counts(owner_id);
            return;
        }
        if flags.is_empty() {
            return;
        }
        let mut clear_bits: u32 = 0;
        let mut became_empty = false;
        if let Some(counts) = self.owner_flag_counts.get_mut(owner_id) {
            for fl in flags {
                if let Some(c) = counts.get_mut(fl.as_str()) {
                    if *c <= 1 {
                        counts.remove(fl.as_str());
                        clear_bits |= behavior_flag_bit(fl);
                    } else {
                        *c -= 1;
                    }
                }
            }
            became_empty = counts.is_empty();
        }
        if became_empty {
            if let Some(slot) = self.get_owner_id(owner_id) {
                let s = slot as usize;
                if (self.owner_flag_bits[s] & 1) != 0 {
                    self.bump_view_stat_epoch(owner_id);
                }
                self.owner_flag_bits[s] = 0;
            }
            self.owner_flag_counts.remove(owner_id);
        } else if clear_bits != 0 {
            if (clear_bits & 1) != 0 {
                self.bump_view_stat_epoch(owner_id);
            }
            if let Some(slot) = self.get_owner_id(owner_id) {
                self.owner_flag_bits[slot as usize] &= !clear_bits;
            }
        }
    }

    pub fn set_reinit_zero_props(&mut self, owner_id: &str, props: FxHashSet<String>) {
        if props.is_empty() {
            self.reinit_zero_props_by_owner.remove(owner_id);
        } else {
            self.reinit_zero_props_by_owner
                .insert(owner_id.to_string(), props);
        }
        self.invalidate_stat_cache(owner_id);
    }

    pub fn set_reinit_zero_prop(&mut self, owner_id: &str, prop: &str, is_zero: bool) {
        if is_zero {
            self.reinit_zero_props_by_owner
                .entry(owner_id.to_string())
                .or_default()
                .insert(prop.to_string());
        } else if let Some(set) = self.reinit_zero_props_by_owner.get_mut(owner_id) {
            set.remove(prop);
            if set.is_empty() {
                self.reinit_zero_props_by_owner.remove(owner_id);
            }
        }
        self.invalidate_stat_cache(owner_id);
    }

    pub fn set_modifier_is_halo(&mut self, uid: u64, is_halo: bool) {
        if let Some(m) = self.by_uid.get_mut(&uid) {
            m.is_halo = is_halo;
        }
    }

    pub fn set_caster_snapshot(&mut self, uid: u64, snap: CasterSnapshot) {
        if let Some(m) = self.by_uid.get_mut(&uid) {
            m.caster_snapshot = Some(snap);
        }
    }

    pub fn record_sub_modifier_link(
        &mut self,
        parent_uid: u64,
        target_id: String,
        sub_name: String,
        child_uid: u64,
    ) {
        if let Some(m) = self.by_uid.get_mut(&parent_uid) {
            if !m
                .sub_modifier_links
                .iter()
                .any(|(t, n, u)| t == &target_id && n == &sub_name && *u == child_uid)
            {
                m.sub_modifier_links.push((target_id, sub_name, child_uid));
            }
        }
    }

    pub fn get_modifier(&self, uid: u64) -> Option<&VmModifierInstance> {
        self.by_uid.get(&uid).filter(|m| !m.destroyed)
    }

    pub fn get_modifier_mut(&mut self, uid: u64) -> Option<&mut VmModifierInstance> {
        let m = self.by_uid.get_mut(&uid)?;
        if m.destroyed {
            return None;
        }
        if self.owner_flags_dirty.is_empty() || !self.owner_flags_dirty.contains(&m.owner_id) {
            self.owner_flag_counts.remove(&m.owner_id);
            if m.owner_slot != u16::MAX {
                self.owner_flag_bits[m.owner_slot as usize] = 0;
            }
            self.owner_flags_dirty.insert(m.owner_id.clone());
        }
        Some(m)
    }

    /// Internal fast mutable accessor for callers that are guaranteed NOT to mutate `behavior_flags`
    /// (e.g. `range_states`, `stats_detached`, `dynamic_values`, `shield_value`, `team_block_cur`, etc.).
    #[inline]
    pub(crate) fn get_modifier_mut_preserving_flags(
        &mut self,
        uid: u64,
    ) -> Option<&mut VmModifierInstance> {
        self.by_uid.get_mut(&uid).filter(|m| !m.destroyed)
    }

    /// Zero-allocation slice of modifier UIDs for `owner_id` (optionally filtered by `name`).
    /// Callers must check `!m.destroyed` when reading each UID from `by_uid`.
    #[inline]
    pub fn owner_modifier_uids_slice(&self, owner_id: &str, name: Option<&str>) -> &[u64] {
        let src = match name {
            Some(n) => self.by_owner_name.get(owner_id).and_then(|m| m.get(n)),
            None => self.get_owner_id(owner_id).map(|s| &self.by_owner[s as usize]),
        };
        src.map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn get_owner_modifier_uids(&self, owner_id: &str, name: Option<&str>) -> Vec<u64> {
        let src = match name {
            Some(n) => self.by_owner_name.get(owner_id).and_then(|m| m.get(n)),
            None => self.get_owner_id(owner_id).map(|s| &self.by_owner[s as usize]),
        };
        let Some(uids) = src else {
            return Vec::new();
        };
        uids.iter()
            .copied()
            .filter(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
            .collect()
    }

    pub fn has_modifier(&self, owner_id: &str, name: &str, caster_id: Option<&str>) -> bool {
        let Some(uids) = self.by_owner_name.get(owner_id).and_then(|m| m.get(name)) else {
            return false;
        };
        uids.iter().any(|u| {
            self.by_uid.get(u).is_some_and(|m| {
                !m.destroyed && caster_id.map_or(true, |cid| m.caster_id == cid)
            })
        })
    }

    pub(crate) fn has_other_active_modifier(
        &self,
        owner_id: &str,
        name: &str,
        exclude_uid: u64,
        exclude_stats_detached: bool,
    ) -> bool {
        let Some(uids) = self.by_owner_name.get(owner_id).and_then(|m| m.get(name)) else {
            return false;
        };
        uids.iter().any(|&u| {
            u != exclude_uid
                && self
                    .by_uid
                    .get(&u)
                    .is_some_and(|m| !m.destroyed && (!exclude_stats_detached || !m.stats_detached))
        })
    }

    pub(crate) fn collect_dependency_on_remove_uids(
        &self,
        owner_id: &str,
        dep_name: &str,
        exclude_uid: u64,
        exclude_stats_detached: bool,
    ) -> Vec<u64> {
        let Some(slot) = self.get_owner_id(owner_id) else {
            return Vec::new();
        };
        let uids = &self.by_owner[slot as usize];
        let mut out = Vec::new();
        for &u in uids {
            if u == exclude_uid {
                continue;
            }
            if self.by_uid.get(&u).is_some_and(|dm| {
                !dm.destroyed
                    && (!exclude_stats_detached || !dm.stats_detached)
                    && dm.dependency_on_remove.as_deref() == Some(dep_name)
            }) {
                out.push(u);
            }
        }
        out
    }

    pub fn has_behavior_flag(
        &self,
        owner_id: &str,
        flag: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> bool {
        if caster_filter.is_none()
            && (self.owner_flags_dirty.is_empty() || !self.owner_flags_dirty.contains(owner_id))
        {
            let bit = behavior_flag_bit(flag);
            if bit != 0 {
                return self
                    .get_owner_id(owner_id)
                    .is_some_and(|s| (self.owner_flag_bits[s as usize] & bit) != 0);
            }
            return self
                .owner_flag_counts
                .get(owner_id)
                .is_some_and(|counts| counts.get(flag).is_some_and(|&c| c > 0));
        }
        let Some(slot) = self.get_owner_id(owner_id) else {
            return false;
        };
        let uids = &self.by_owner[slot as usize];
        for &uid in uids {
            if let Some(m) = self.by_uid.get(&uid) {
                if m.destroyed || m.behavior_flags.is_empty() {
                    continue;
                }
                if let Some(cf) = caster_filter {
                    if !cf.contains(&m.caster_id) {
                        continue;
                    }
                }
                if m.behavior_flags.contains(flag) {
                    return true;
                }
            }
        }
        false
    }

    pub fn get_base_damage_multi_ratio(&self, entity_id: &str) -> f64 {
        if entity_id.is_empty() || entity_id == "__LEVEL__" || entity_id == "__LIGHT_TEAM__" {
            return 1.0;
        }
        let mut mult = 1.0;
        if let Some(slot) = self.get_owner_id(entity_id) {
            for &uid in &self.owner_prop_uids[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed && !m.properties.is_empty() {
                        if let Some(&v) = m.properties.get("BaseDamageMultiRatio") {
                            if v > 0.0 {
                                mult *= v;
                            }
                        }
                    }
                }
            }
        }
        mult
    }

    pub fn get_level_final_damage_added_ratio(&self, entity_id: &str) -> f64 {
        if entity_id.is_empty() || entity_id == "__LEVEL__" || entity_id == "__LIGHT_TEAM__" {
            return 0.0;
        }
        let mut total = 0.0;
        if let Some(slot) = self.get_owner_id(entity_id) {
            for &uid in &self.owner_prop_uids[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed && !m.properties.is_empty() {
                        if let Some(&v) = m.properties.get("Level_FinalDamageAddedRatio") {
                            total += v;
                        }
                    }
                }
            }
        }
        total
    }

    pub fn get_element_res_pen(&self, entity_id: &str, element: &str) -> f64 {
        if entity_id.is_empty() || entity_id == "__LEVEL__" || entity_id == "__LIGHT_TEAM__" {
            return 0.0;
        }
        let Some(prop) = element_penetrate_prop(element) else {
            return 0.0;
        };
        let mut total = 0.0;
        if let Some(slot) = self.get_owner_id(entity_id) {
            for &uid in &self.owner_prop_uids[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed && !m.properties.is_empty() {
                        if let Some(&v) = m.properties.get(prop) {
                            total += v;
                        }
                    }
                }
            }
        }
        total
    }

    pub fn get_modifier_property_sum(&self, entity_id: &str, prop: &str) -> f64 {
        if entity_id.is_empty() || entity_id == "__LEVEL__" || entity_id == "__LIGHT_TEAM__" {
            return 0.0;
        }
        let mut total = 0.0;
        if let Some(slot) = self.get_owner_id(entity_id) {
            for &uid in &self.owner_prop_uids[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed && !m.properties.is_empty() {
                        if let Some(&v) = m.properties.get(prop) {
                            total += v;
                        }
                    }
                }
            }
        }
        total
    }

    pub fn get_modifier_property_max(&self, entity_id: &str, prop: &str) -> Option<f64> {
        if entity_id.is_empty() || entity_id == "__LEVEL__" || entity_id == "__LIGHT_TEAM__" {
            return None;
        }
        let mut best: Option<f64> = None;
        if let Some(slot) = self.get_owner_id(entity_id) {
            for &uid in &self.owner_prop_uids[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed && !m.properties.is_empty() {
                        if let Some(&v) = m.properties.get(prop) {
                            best = Some(match best {
                                Some(cur) => cur.max(v),
                                None => v,
                            });
                        }
                    }
                }
            }
        }
        best
    }

    /// Add / stack / refresh / replace a Modifier following official `StackingType` rules.
    pub fn add_modifier<F>(
        &mut self,
        bundle: &CompiledAbilityBundle,
        params: AddModifierParams<'_>,
        mut hash_resolver: F,
    ) -> Option<AddModifierOutcome>
    where
        F: FnMut(i32) -> f64,
    {
        let eff_mod_name = if !params.mod_name.is_empty() {
            params.mod_name
        } else {
            params.reference_mod_name
        };
        if eff_mod_name.is_empty() {
            return None;
        }

        let def_with_id = bundle
            .lookup_modifier_with_id(eff_mod_name, params.ability_name)
            .or_else(|| {
                if !params.reference_mod_name.is_empty()
                    && params.reference_mod_name != eff_mod_name
                {
                    bundle.lookup_modifier_with_id(params.reference_mod_name, params.ability_name)
                } else {
                    None
                }
            });
        static DEFAULT_MODIFIER_DEF: std::sync::OnceLock<ModifierDef> = std::sync::OnceLock::new();
        let (def_id, def) = def_with_id.unwrap_or_else(|| {
            (
                u32::MAX,
                DEFAULT_MODIFIER_DEF.get_or_init(ModifierDef::default),
            )
        });

        // DependencyOnAdd check
        if let Some(dep_name) = &def.dependency_on_add {
            if !self.has_modifier(params.owner_id, dep_name, None) {
                return None;
            }
        }

        // Official Endurance / EnduranceLogicOnly CC immunity (bypassed by STAT_ForceControl)
        let is_force_ctrl = def.behavior_flags.contains("STAT_ForceControl");
        let is_ctrl = def.behavior_flags.contains("STAT_CTRL")
            || def.behavior_flags.contains("DisableAction")
            || eff_mod_name == "MCommon_Entangle";
        if is_ctrl
            && !is_force_ctrl
            && (self.has_behavior_flag(params.owner_id, "EnduranceLogicOnly", None)
                || self.has_behavior_flag(params.owner_id, "Endurance", None))
        {
            return None;
        }

        let stacking = def.stacking.clone();

        let cfg_count = if params.count.is_none() {
            def.count
                .as_ref()
                .map(|c| c.eval(&mut hash_resolver, 1.0).round_ties_even() as i32)
        } else {
            None
        };
        let init_count_val = params.count.or(cfg_count);

        let mut eff_max_layer = params.max_layer.or_else(|| {
            def.max_layer
                .as_ref()
                .map(|ml| ml.eval(&mut hash_resolver, 1.0).round_ties_even() as i32)
        });
        if eff_max_layer.is_none() {
            if stacking == StackingType::Stack
                || init_count_val.is_some_and(|c| c > 1)
                || def.layer_add_when_stack.is_some()
                || params.is_layer_add
            {
                eff_max_layer = Some(99.max(init_count_val.unwrap_or(1)));
            } else {
                eff_max_layer = Some(1);
            }
        }
        let mut eff_max_layer = eff_max_layer.unwrap();

        let mut eff_life = params.life_time.or_else(|| {
            def.life_time
                .as_ref()
                .map(|lt| lt.eval(&mut hash_resolver, 1.0))
        });
        if eff_life.is_some_and(|lt| lt < 0.0) {
            eff_life = None;
        }
        if let Some(lt) = eff_life {
            if !self.bind_value_deltas.is_empty() && !def.behavior_flags.is_empty() {
                let delta = self.bind_value_life_time_delta(params.owner_id, &def.behavior_flags);
                if delta != 0.0 {
                    eff_life = Some((lt + delta).max(0.0));
                }
            }
        }

        // Resolve Stacking collisions without allocating temporary Vec<u64>
        let mut target_existing_uid: Option<u64> = None;
        let mut replaced_existing = false;

        match stacking {
            StackingType::ReplaceByCaster | StackingType::Stack => {
                if let Some(uids) = self
                    .by_owner_name
                    .get(params.owner_id)
                    .and_then(|m| m.get(eff_mod_name))
                {
                    for &uid in uids {
                        if self
                            .by_uid
                            .get(&uid)
                            .is_some_and(|m| !m.destroyed && m.caster_id == params.caster_id)
                        {
                            target_existing_uid = Some(uid);
                            break;
                        }
                    }
                }
            }
            StackingType::Unique | StackingType::EntityUnique => {
                let first_uid = self
                    .by_owner_name
                    .get(params.owner_id)
                    .and_then(|m| m.get(eff_mod_name))
                    .and_then(|uids| {
                        uids.iter()
                            .copied()
                            .find(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
                    });
                if let Some(first_uid) = first_uid {
                    if !def.sub_modifiers.is_empty() && !def.has_explicit_stacking {
                        self.destroy_modifier(bundle, first_uid);
                        replaced_existing = true;
                    } else {
                        return Some(AddModifierOutcome {
                            uid: first_uid,
                            is_new: false,
                            replaced_existing: false,
                            skipped_unique: true,
                            is_transient_replace_dip: false,
                        });
                    }
                }
            }
            StackingType::RetainGlobalLatest => {
                let to_destroy: Vec<u64> = self
                    .by_uid
                    .values()
                    .filter(|m| {
                        !m.destroyed && m.owner_id != params.owner_id && m.name == eff_mod_name
                    })
                    .map(|m| m.uid)
                    .collect();
                for uid in to_destroy {
                    self.destroy_modifier(bundle, uid);
                }
                target_existing_uid = self
                    .by_owner_name
                    .get(params.owner_id)
                    .and_then(|m| m.get(eff_mod_name))
                    .and_then(|uids| {
                        uids.iter()
                            .copied()
                            .find(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
                    });
            }
            StackingType::RetainGlobalLatestUnique => {
                let to_destroy: Vec<u64> = self
                    .by_uid
                    .values()
                    .filter(|m| {
                        !m.destroyed && m.owner_id != params.owner_id && m.name == eff_mod_name
                    })
                    .map(|m| m.uid)
                    .collect();
                for uid in to_destroy {
                    self.destroy_modifier(bundle, uid);
                }
                if let Some(first_uid) = self
                    .by_owner_name
                    .get(params.owner_id)
                    .and_then(|m| m.get(eff_mod_name))
                    .and_then(|uids| {
                        uids.iter()
                            .copied()
                            .find(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
                    })
                {
                    return Some(AddModifierOutcome {
                        uid: first_uid,
                        is_new: false,
                        replaced_existing: false,
                        skipped_unique: true,
                        is_transient_replace_dip: false,
                    });
                }
            }
            StackingType::Replace
            | StackingType::Refresh
            | StackingType::Merge
            | StackingType::ReplaceButKeepLifeTime
            | StackingType::Prolong => {
                target_existing_uid = self
                    .by_owner_name
                    .get(params.owner_id)
                    .and_then(|m| m.get(eff_mod_name))
                    .and_then(|uids| {
                        uids.iter()
                            .copied()
                            .find(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
                    });
            }
            StackingType::Multiple | StackingType::Unknown(_) => {}
        }

        let is_new = target_existing_uid.is_none();
        let uid = if let Some(exist_uid) = target_existing_uid {
            let eff_count = if let Some(c) = params.count {
                c
            } else if let Some(la) = &def.layer_add_when_stack {
                la.eval(&mut hash_resolver, 1.0).round_ties_even() as i32
            } else if let Some(cc) = cfg_count {
                if matches!(
                    stacking,
                    StackingType::Replace
                        | StackingType::ReplaceByCaster
                        | StackingType::Refresh
                        | StackingType::RetainGlobalLatest
                ) {
                    cc
                } else {
                    1
                }
            } else {
                1
            };

            let mod_inst = self.by_uid.get_mut(&exist_uid)?;
            if params.max_layer.is_none() && def.max_layer.is_none() && mod_inst.max_layer > 1 {
                eff_max_layer = mod_inst.max_layer;
            }
            let is_replace_count = matches!(
                stacking,
                StackingType::Replace
                    | StackingType::ReplaceByCaster
                    | StackingType::Refresh
                    | StackingType::RetainGlobalLatest
            ) && !params.is_layer_add
                && def.layer_add_when_stack.is_none()
                && params.max_layer.is_none()
                && def.max_layer.is_none();

            if eff_count < 0 {
                mod_inst.layer = (mod_inst.layer + eff_count).max(0);
            } else if eff_count == 0
                && (params.is_layer_add || def.layer_add_when_stack.is_some())
            {
                mod_inst.layer = mod_inst.layer.min(eff_max_layer);
            } else if (cfg_count.is_some()
                && params.count.is_none()
                && matches!(
                    stacking,
                    StackingType::Replace
                        | StackingType::ReplaceByCaster
                        | StackingType::Refresh
                        | StackingType::RetainGlobalLatest
                ))
                || (params.count.is_some() && is_replace_count)
            {
                mod_inst.layer = eff_count.max(1).min(eff_max_layer);
            } else if eff_max_layer > 1 {
                mod_inst.layer = (mod_inst.layer + eff_count.max(1)).min(eff_max_layer);
            } else {
                mod_inst.layer = eff_count.max(1);
            }
            mod_inst.max_layer = eff_max_layer;

            match stacking {
                StackingType::ReplaceButKeepLifeTime => {}
                StackingType::Prolong => {
                    if let Some(lt) = eff_life {
                        mod_inst.life_time = Some(mod_inst.life_time.unwrap_or(0.0) + lt);
                    }
                }
                _ => {
                    if eff_life.is_some() {
                        mod_inst.life_time = eff_life;
                    } else if matches!(
                        stacking,
                        StackingType::Replace
                            | StackingType::ReplaceByCaster
                            | StackingType::RetainGlobalLatest
                    ) && is_replace_count
                        && def.life_time.is_none()
                    {
                        mod_inst.life_time = None;
                    }
                }
            }
            for &(h, v) in &def.default_dynamic_floats {
                mod_inst.dynamic_values.entry(h).or_insert(v);
            }
            for (h, v) in params.resolved_dynamics {
                mod_inst.dynamic_values.insert(h, v);
            }

            for (k, s) in params.custom_strings {
                mod_inst.custom_strings.insert(k, s);
            }
            if !params.ability_name.is_empty() {
                mod_inst.ability_name = params.ability_name.to_string();
            }
            if !params.reference_mod_name.is_empty() {
                mod_inst.reference_mod_name = params.reference_mod_name.to_string();
            }
            if !def.value_binds.is_empty() {
                mod_inst.value_binds = def.value_binds.clone();
            }
            let filled_flags = mod_inst.behavior_flags.is_empty() && !def.behavior_flags.is_empty();
            if filled_flags {
                mod_inst.behavior_flags = def.behavior_flags.clone();
            }
            if filled_flags {
                if def.behavior_flags.contains("TeamBlock") {
                    self.record_team_block_uid(exist_uid);
                }
                self.add_owner_flags(params.owner_id, &def.behavior_flags);
            }
            exist_uid
        } else {
            let new_uid = self.next_uid;
            self.next_uid += 1;
            let order = self.next_order;
            self.next_order += 1;

            let init_layer = if params.is_layer_add && params.count.is_some() {
                params.count.unwrap().max(0).min(eff_max_layer)
            } else {
                init_count_val.unwrap_or(1).max(1).min(eff_max_layer)
            };

            let mut cstrs = FxHashMap::default();
            for (k, v) in &def.default_dynamic_strings {
                cstrs.insert(k.clone(), v.clone());
            }
            for (k, v) in params.custom_strings {
                cstrs.insert(k, v);
            }
            let mut dvals = FxHashMap::default();
            for &(h, v) in &def.default_dynamic_floats {
                dvals.insert(h, v);
            }
            for (h, v) in params.resolved_dynamics {
                dvals.insert(h, v);
            }

            let status_type = bundle
                .get_modifier_status_type_for_name(eff_mod_name, def)
                .to_string();
            let owner_slot = if params.owner_id.is_empty() {
                u16::MAX
            } else {
                self.intern_owner_id(params.owner_id)
            };
            let inst = VmModifierInstance {
                uid: new_uid,
                spawn_order: order,
                def_id,
                owner_slot,
                name: eff_mod_name.to_string(),
                caster_id: params.caster_id.to_string(),
                owner_id: params.owner_id.to_string(),
                ability_name: params.ability_name.to_string(),
                reference_mod_name: params.reference_mod_name.to_string(),
                layer: init_layer,
                max_layer: eff_max_layer,
                life_time: eff_life,
                life_step_moment: if def.life_step_moment.is_empty() {
                    "TurnEnd".to_string()
                } else {
                    def.life_step_moment.clone()
                },
                stacking: stacking.clone(),
                status_type,
                behavior_flags: def.behavior_flags.clone(),
                dynamic_values: dvals,
                properties: FxHashMap::default(),
                convert_properties: FxHashMap::default(),
                custom_strings: cstrs,
                value_binds: def.value_binds.clone(),
                dependency_on_remove: def.dependency_on_remove.clone(),
                sub_modifier_links: Vec::new(),
                is_halo: false,
                halo_parent_uid: params.halo_parent_uid,
                range_states: FxHashMap::default(),
                shield_value: 0.0,
                shield_max: 0.0,
                team_block_rate: 1.0,
                team_block_max: 0.0,
                team_block_cur: 0.0,
                team_block_predicate: None,
                single_block_max: 0.0,
                single_block_cur: 0.0,
                saved_toughness_dmg_reduction: None,
                attached_departed: false,
                attached_departed_targets: FxHashSet::default(),
                attached_unselectable: false,
                attached_unselectable_targets: FxHashSet::default(),
                attached_unselectable_team_entries: Vec::new(),
                enabled_negative_hp: false,
                enabled_negative_hp_targets: FxHashSet::default(),
                applied_lock_action_delay: false,
                stacked_weaknesses: FxHashMap::default(),
                weak_resistance_deltas: FxHashMap::default(),
                stacked_status_resistance: FxHashMap::default(),
                disabled_skill_types: FxHashSet::default(),
                allowed_insert_custom_tags: FxHashSet::default(),
                attached_crazy_ai_behaviors: FxHashMap::default(),
                attached_blocked_commands: FxHashMap::default(),
                stacked_red_stance: (0.0, 0),
                destroyed: false,
                stats_detached: false,
                caster_snapshot: None,
            };

            self.by_uid.insert(new_uid, inst);
            if owner_slot != u16::MAX {
                self.by_owner[owner_slot as usize].push(new_uid);
            }
            if let Some(by_name) = self.by_owner_name.get_mut(params.owner_id) {
                if let Some(list) = by_name.get_mut(eff_mod_name) {
                    list.push(new_uid);
                } else {
                    by_name.insert(eff_mod_name.to_string(), vec![new_uid]);
                }
            } else {
                let mut by_name = FxHashMap::default();
                by_name.insert(eff_mod_name.to_string(), vec![new_uid]);
                self.by_owner_name
                    .insert(params.owner_id.to_string(), by_name);
            }
            for ev_name in def.callbacks_by_event.keys() {
                self.register_event_uid(ev_name, params.owner_id, owner_slot, new_uid);
            }
            if !def.on_property_change.is_empty() {
                self.apc_watcher_uids.push(new_uid);
                if let Some(list) = self.apc_watcher_by_owner.get_mut(params.owner_id) {
                    list.push(new_uid);
                } else {
                    self.apc_watcher_by_owner
                        .insert(params.owner_id.to_string(), vec![new_uid]);
                }
            }
            if !def.on_dynamic_value_change.is_empty() {
                self.dvc_watcher_uids.push(new_uid);
                for w in def.on_dynamic_value_change.iter() {
                    let list = self.dvc_watcher_by_key.entry(w.key_hash).or_default();
                    if !list.contains(&new_uid) {
                        list.push(new_uid);
                    }
                }
            }
            if !def.on_elation_point_change.is_empty() {
                self.epc_watcher_uids.push(new_uid);
            }
            if def.behavior_flags.contains("TeamBlock") {
                self.record_team_block_uid(new_uid);
            }
            self.add_owner_flags(params.owner_id, &def.behavior_flags);
            self.bump_stat_epoch_for_owner(params.owner_id);
            new_uid
        };

        if eff_mod_name == "OneMorePerTurn" && !params.owner_id.is_empty() {
            self.one_more_per_turn_owners
                .insert(params.owner_id.to_string());
        }

        let is_transient_replace_dip = !is_new
            && matches!(stacking, StackingType::ReplaceByCaster)
            && eff_max_layer == 1
            && def.layer_add_when_stack.is_none()
            && !params.is_layer_add
            && params.owner_id != "__LEVEL__"
            && params.owner_id != "__LIGHT_TEAM__"
            && self.by_uid.get(&uid).is_some_and(|m| {
                !m.properties.is_empty()
                    && !m.properties.keys().any(|p| is_max_hp_affecting_prop(p))
            });

        // Apply static Properties from ModifierDef
        if !def.static_properties.is_empty() {
            let mut static_vals: Vec<(&str, f64)> = Vec::with_capacity(def.static_properties.len());
            let mut wrote_stat_prop = false;
            let mut wrote_view_prop = false;
            if let Some(m) = self.by_uid.get(&uid) {
                for (prop_name, spec) in &def.static_properties {
                    let val = spec.eval(
                        |h| {
                            if let Some(bv) = m.resolve_bound_value(h) {
                                return bv;
                            }
                            if let Some(&dv) = m.dynamic_values.get(&h) {
                                return dv;
                            }
                            hash_resolver(h)
                        },
                        0.0,
                    );
                    if val != 0.0 {
                        if is_stat_affecting_prop(prop_name) {
                            wrote_stat_prop = true;
                            if is_view_stat_prop(prop_name) {
                                wrote_view_prop = true;
                            }
                        }
                        static_vals.push((prop_name.as_str(), val));
                    }
                }
            }
            if !static_vals.is_empty() {
                let mut cleared_stat_prop = false;
                let mut cleared_view_prop = false;
                if let Some(m) = self.by_uid.get_mut(&uid) {
                    if !is_new {
                        cleared_stat_prop = m.properties.keys().any(|p| is_stat_affecting_prop(p));
                        cleared_view_prop = m.properties.keys().any(|p| is_view_stat_prop(p));
                        m.properties.clear();
                        m.convert_properties.clear();
                    }
                    for (pn, val) in static_vals {
                        if let Some(v) = m.properties.get_mut(pn) {
                            *v += val;
                        } else {
                            m.properties.insert(pn.to_string(), val);
                        }
                    }
                }
                self.mark_uid_has_props(params.owner_id, uid);
                if wrote_stat_prop || cleared_stat_prop {
                    self.invalidate_stat_cache_ex(
                        params.owner_id,
                        replaced_existing || wrote_view_prop || cleared_view_prop,
                    );
                } else {
                    self.bump_stat_epoch_for_owner(params.owner_id);
                    if replaced_existing {
                        self.bump_view_stat_epoch(params.owner_id);
                    }
                }
            }
        }

        // Same-turn TurnEnd skip registration
        if let Some(m) = self.by_uid.get(&uid) {
            if m.life_time.is_some()
                && m.life_step_moment == "TurnEnd"
                && (is_new
                    || !matches!(
                        stacking,
                        StackingType::ReplaceButKeepLifeTime | StackingType::Prolong
                    ))
            {
                if params.current_turn_entity == Some(params.owner_id)
                    && self
                        .turn_end_ticked_turn_key
                        .as_ref()
                        .is_none_or(|(k_ent, k_tid)| {
                            k_ent != params.owner_id || *k_tid != params.current_turn_id
                        })
                {
                    self.skip_turn_end_uids.insert(uid);
                }
            }
        }

        Some(AddModifierOutcome {
            uid,
            is_new,
            replaced_existing,
            skipped_unique: false,
            is_transient_replace_dip,
        })
    }

    /// Temporarily clear a modifier's properties during a `ReplaceByCaster` transient dip
    /// so `OnAbilityPropertyChange` observes the momentary drop (1-to-1 with Python).
    pub fn take_modifier_props_for_transient_dip(
        &mut self,
        uid: u64,
    ) -> Option<(String, FxHashMap<String, f64>, FxHashMap<String, f64>)> {
        let m = self.by_uid.get_mut(&uid)?;
        if m.destroyed {
            return None;
        }
        let owner_id = m.owner_id.clone();
        let props = std::mem::take(&mut m.properties);
        let conv = std::mem::take(&mut m.convert_properties);
        if !props.is_empty() {
            self.unmark_uid_has_props(&owner_id, uid);
        }
        self.invalidate_stat_cache(&owner_id);
        Some((owner_id, props, conv))
    }

    /// Restore a modifier's properties after a `ReplaceByCaster` transient dip check.
    pub fn restore_modifier_props_after_transient_dip(
        &mut self,
        uid: u64,
        props: FxHashMap<String, f64>,
        conv: FxHashMap<String, f64>,
    ) {
        let has_props = !props.is_empty();
        let owner_id = if let Some(m) = self.by_uid.get_mut(&uid) {
            m.properties = props;
            m.convert_properties = conv;
            Some(m.owner_id.clone())
        } else {
            None
        };
        if let Some(oid) = owner_id {
            if has_props {
                self.mark_uid_has_props(&oid, uid);
            } else {
                self.unmark_uid_has_props(&oid, uid);
            }
            self.invalidate_stat_cache(&oid);
        }
    }

    /// Clear dynamic `properties` & `convert_properties` before `OnStack` and re-apply static
    /// `Properties` from `ModifierDef` (1-to-1 with `modifier_engine.py::add_modifier`).
    pub fn reset_properties_for_on_stack<F>(
        &mut self,
        bundle: &CompiledAbilityBundle,
        uid: u64,
        mut hash_resolver: F,
    ) where
        F: FnMut(i32) -> f64,
    {
        let mut had_props = false;
        let mut had_stat_props = false;
        let mut had_view_props = false;
        let mut wrote_static = false;
        let mut wrote_stat_props = false;
        let mut wrote_view_props = false;
        let owner_id = {
            let Some(m) = self.by_uid.get_mut(&uid) else {
                return;
            };
            if m.destroyed {
                return;
            }
            if !m.properties.is_empty() || !m.convert_properties.is_empty() {
                had_props = true;
                had_stat_props = m.properties.keys().any(|p| is_stat_affecting_prop(p));
                had_view_props = m.properties.keys().any(|p| is_view_stat_prop(p));
                m.properties.clear();
                m.convert_properties.clear();
            }
            if let Some(def) = bundle.lookup_instance_modifier(
                m.def_id,
                &m.name,
                &m.reference_mod_name,
                &m.ability_name,
            ) {
                if !def.static_properties.is_empty() {
                    for (prop_name, spec) in &def.static_properties {
                        let val = spec.eval(
                            |h| {
                                if let Some(bv) = m.resolve_bound_value(h) {
                                    return bv;
                                }
                                if let Some(&dv) = m.dynamic_values.get(&h) {
                                    return dv;
                                }
                                hash_resolver(h)
                            },
                            0.0,
                        );
                        if val != 0.0 {
                            if is_stat_affecting_prop(prop_name) {
                                wrote_stat_props = true;
                                if is_view_stat_prop(prop_name) {
                                    wrote_view_props = true;
                                }
                            }
                            if let Some(v) = m.properties.get_mut(prop_name.as_str()) {
                                *v += val;
                            } else {
                                m.properties.insert(prop_name.clone(), val);
                            }
                            wrote_static = true;
                        }
                    }
                }
            }
            if had_stat_props || wrote_stat_props {
                if m.owner_slot != u16::MAX {
                    self.stat_cache_by_owner[m.owner_slot as usize].valid_mask = 0;
                }
                self.stat_epoch = self.stat_epoch.wrapping_add(1);
                if (had_view_props || wrote_view_props)
                    && (m.owner_id.is_empty() || !m.owner_id.starts_with("__"))
                {
                    self.view_stat_epoch = self.view_stat_epoch.wrapping_add(1);
                }
                if m.owner_id.is_empty() {
                    self.global_stat_epoch = self.stat_epoch;
                    self.entity_stat_epoch = self.stat_epoch;
                } else {
                    if !m.owner_id.starts_with("__") {
                        self.entity_stat_epoch = self.stat_epoch;
                    }
                    if m.owner_slot != u16::MAX {
                        self.owner_stat_epochs[m.owner_slot as usize] = self.stat_epoch;
                    }
                }
            } else if had_props || wrote_static {
                self.stat_epoch = self.stat_epoch.wrapping_add(1);
                if m.owner_id.is_empty() {
                    self.global_stat_epoch = self.stat_epoch;
                    self.entity_stat_epoch = self.stat_epoch;
                } else {
                    if !m.owner_id.starts_with("__") {
                        self.entity_stat_epoch = self.stat_epoch;
                    }
                    if m.owner_slot != u16::MAX {
                        self.owner_stat_epochs[m.owner_slot as usize] = self.stat_epoch;
                    }
                }
            }
            if wrote_static {
                Some((m.owner_id.clone(), true))
            } else if had_props {
                Some((m.owner_id.clone(), false))
            } else {
                None
            }
        };
        if let Some((oid, has_now)) = owner_id {
            if has_now {
                self.mark_uid_has_props(&oid, uid);
            } else {
                self.unmark_uid_has_props(&oid, uid);
            }
        }
    }

    /// Stack or refresh a dynamic property on a modifier, maintaining `*Convert` isolation.
    pub fn stack_property(
        &mut self,
        uid: u64,
        prop_name: &str,
        value: f64,
        is_convert: bool,
        is_refresh: bool,
    ) {
        let (became_nonempty, owner_for_idx) = {
            let Some(m) = self.by_uid.get_mut(&uid) else {
                return;
            };
            if m.destroyed {
                return;
            }
            let was_empty = m.properties.is_empty();
            let changed = if is_refresh {
                if let Some(v) = m.properties.get_mut(prop_name) {
                    let diff = v.to_bits() != value.to_bits();
                    *v = value;
                    diff
                } else {
                    m.properties.insert(prop_name.to_string(), value);
                    true
                }
            } else if let Some(v) = m.properties.get_mut(prop_name) {
                *v += value;
                value != 0.0
            } else {
                m.properties.insert(prop_name.to_string(), value);
                value != 0.0
            };
            if let Some(base_prop) = convert_property_pair(prop_name) {
                if is_refresh {
                    if let Some(v) = m.convert_properties.get_mut(base_prop) {
                        *v = value;
                    } else {
                        m.convert_properties.insert(base_prop.to_string(), value);
                    }
                } else if let Some(v) = m.convert_properties.get_mut(base_prop) {
                    *v += value;
                } else {
                    m.convert_properties.insert(base_prop.to_string(), value);
                }
            } else if is_convert {
                if is_refresh {
                    if let Some(v) = m.convert_properties.get_mut(prop_name) {
                        *v = value;
                    } else {
                        m.convert_properties.insert(prop_name.to_string(), value);
                    }
                } else if let Some(v) = m.convert_properties.get_mut(prop_name) {
                    *v += value;
                } else {
                    m.convert_properties.insert(prop_name.to_string(), value);
                }
            }
            if changed {
                if is_stat_affecting_prop(prop_name) && m.owner_slot != u16::MAX {
                    self.stat_cache_by_owner[m.owner_slot as usize].valid_mask = 0;
                }
                self.stat_epoch = self.stat_epoch.wrapping_add(1);
                if is_view_stat_prop(prop_name)
                    && (m.owner_id.is_empty() || !m.owner_id.starts_with("__"))
                {
                    self.view_stat_epoch = self.view_stat_epoch.wrapping_add(1);
                }
                if m.owner_id.is_empty() {
                    self.global_stat_epoch = self.stat_epoch;
                    self.entity_stat_epoch = self.stat_epoch;
                } else {
                    if !m.owner_id.starts_with("__") {
                        self.entity_stat_epoch = self.stat_epoch;
                    }
                    if m.owner_slot != u16::MAX {
                        self.owner_stat_epochs[m.owner_slot as usize] = self.stat_epoch;
                    }
                }
            }
            let bn = was_empty && !m.properties.is_empty();
            let oslot = if bn { m.owner_slot } else { u16::MAX };
            (bn, oslot)
        };
        if became_nonempty && owner_for_idx != u16::MAX {
            let list = &mut self.owner_prop_uids[owner_for_idx as usize];
            if !list.contains(&uid) {
                list.push(uid);
            }
        }
    }

    pub fn sum_convert_property(
        &self,
        entity_id: &str,
        convert_prop_name: &str,
        base_prop_name: &str,
    ) -> f64 {
        let mut total = 0.0;
        if let Some(slot) = self.get_owner_id(entity_id) {
            for &uid in &self.by_owner[slot as usize] {
                if let Some(m) = self.by_uid.get(&uid) {
                    if m.destroyed || m.stats_detached {
                        continue;
                    }
                    if let Some(def_props) = self.deferred_prev_props_by_uid.get(&uid) {
                        total += def_props.get(convert_prop_name).copied().unwrap_or(0.0);
                    } else {
                        total += m.convert_properties.get(base_prop_name).copied().unwrap_or(0.0);
                    }
                }
            }
        }
        total
    }

    /// Cached `(flat_sum, pct_sum)` aggregation with 1-to-1 parity to `ModifierEngine.get_stat_sums`.
    pub fn get_stat_sums(
        &mut self,
        entity_name: &str,
        stat_type: StatType,
        exclude_transfers: bool,
        category: Option<StatusCategory>,
        is_enemy: bool,
    ) -> (f64, f64) {
        let slot = stat_cache_slot(exclude_transfers, category, is_enemy);
        let mask = 1u16 << slot;
        let bucket = canonical_stat_bucket(stat_type) as usize;
        let Some(owner_slot) = self.get_owner_id(entity_name) else {
            return (0.0, 0.0);
        };
        let oslot = owner_slot as usize;
        let owner_cache = &self.stat_cache_by_owner[oslot];
        if (owner_cache.valid_mask & mask) != 0 {
            let idx = owner_cache.slot_idx[slot] as usize;
            return owner_cache.tables[idx][bucket];
        }
        let owner_cache = &mut self.stat_cache_by_owner[oslot];
        let idx = if owner_cache.slot_idx[slot] != u8::MAX {
            owner_cache.slot_idx[slot] as usize
        } else {
            let new_idx = owner_cache.tables.len();
            owner_cache.tables.push([(0.0, 0.0); STAT_TYPE_COUNT]);
            owner_cache.slot_idx[slot] = new_idx as u8;
            new_idx
        };
        compute_stat_table_into(
            &mut owner_cache.tables[idx],
            self.by_owner[oslot].as_slice(),
            &self.by_uid,
            &self.deferred_prev_props_by_uid,
            &self.reinit_zero_props_by_owner,
            entity_name,
            exclude_transfers,
            category,
            is_enemy,
        );
        owner_cache.valid_mask |= mask;
        owner_cache.tables[idx][bucket]
    }

    pub fn get_stat_sums_ref(
        &self,
        entity_name: &str,
        stat_type: StatType,
        exclude_transfers: bool,
        category: Option<StatusCategory>,
        is_enemy: bool,
    ) -> (f64, f64) {
        let Some(owner_slot) = self.get_owner_id(entity_name) else {
            return (0.0, 0.0);
        };
        let oslot = owner_slot as usize;
        let slot = stat_cache_slot(exclude_transfers, category, is_enemy);
        let mask = 1u16 << slot;
        let bucket = canonical_stat_bucket(stat_type) as usize;
        let owner_cache = &self.stat_cache_by_owner[oslot];
        if (owner_cache.valid_mask & mask) != 0 {
            let idx = owner_cache.slot_idx[slot] as usize;
            return owner_cache.tables[idx][bucket];
        }
        let mut table = [(0.0, 0.0); STAT_TYPE_COUNT];
        compute_stat_table_into(
            &mut table,
            self.by_owner[oslot].as_slice(),
            &self.by_uid,
            &self.deferred_prev_props_by_uid,
            &self.reinit_zero_props_by_owner,
            entity_name,
            exclude_transfers,
            category,
            is_enemy,
        );
        table[bucket]
    }

    /// Destroy a modifier and cascade-destroy its `sub_modifier_links` and `DependencyOnRemove` dependents.
    /// Returns the list of destroyed UIDs in destruction order.
    pub fn destroy_modifier(&mut self, bundle: &CompiledAbilityBundle, uid: u64) -> Vec<u64> {
        let mut destroyed_uids = Vec::new();
        self.destroy_modifier_inner(bundle, uid, &mut destroyed_uids);
        destroyed_uids
    }

    fn destroy_modifier_inner(
        &mut self,
        bundle: &CompiledAbilityBundle,
        uid: u64,
        destroyed_uids: &mut Vec<u64>,
    ) {
        let (def_id, owner_slot, owner_id, mod_name, ref_name, ability_name, sub_links, had_props, had_stat_props, had_view_props, removed_flags) = {
            let Some(m) = self.by_uid.get_mut(&uid) else {
                return;
            };
            if m.destroyed {
                return;
            }
            m.destroyed = true;
            m.stats_detached = true;
            let flags = if m.behavior_flags.is_empty() {
                None
            } else {
                Some(std::mem::take(&mut m.behavior_flags))
            };
            let hp = !m.properties.is_empty();
            let hsp = hp && m.properties.keys().any(|k| is_stat_affecting_prop(k));
            let hvp = hsp && m.properties.keys().any(|k| is_view_stat_prop(k));
            (
                m.def_id,
                m.owner_slot,
                std::mem::take(&mut m.owner_id),
                std::mem::take(&mut m.name),
                std::mem::take(&mut m.reference_mod_name),
                std::mem::take(&mut m.ability_name),
                std::mem::take(&mut m.sub_modifier_links),
                hp,
                hsp,
                hvp,
                flags,
            )
        };
        destroyed_uids.push(uid);
        if !self.owner_flags_dirty.is_empty() && self.owner_flags_dirty.remove(&owner_id) {
            self.rebuild_owner_flag_counts(&owner_id);
        } else if let Some(ref fls) = removed_flags {
            self.remove_owner_flags(&owner_id, fls);
        }
        if removed_flags
            .as_ref()
            .is_some_and(|fls| fls.contains("TeamBlock"))
        {
            self.remove_team_block_uid(uid);
        }
        if mod_name == "OneMorePerTurn" && !owner_id.is_empty() {
            self.one_more_per_turn_owners.insert(owner_id.clone());
        }

        // Cascade SubModifierList children
        for (_, _, child_uid) in sub_links {
            self.destroy_modifier_inner(bundle, child_uid, destroyed_uids);
        }

        // Remove from indices
        let had_def = self.deferred_prev_props_by_uid.remove(&uid).is_some();
        self.skip_turn_end_uids.remove(&uid);
        if !self.bind_value_deltas.is_empty() {
            self.bind_value_deltas
                .retain(|d| d.source_modifier_uid != Some(uid));
        }
        self.by_uid.remove(&uid);

        if let Some(def) = bundle.lookup_instance_modifier(def_id, &mod_name, &ref_name, &ability_name) {
            for ev_name in def.callbacks_by_event.keys() {
                self.unregister_event_uid(ev_name, &owner_id, owner_slot, uid);
            }
            if !def.on_property_change.is_empty() {
                if !self.apc_watcher_uids.is_empty() {
                    self.apc_watcher_uids.retain(|&u| u != uid);
                }
                if let Some(list) = self.apc_watcher_by_owner.get_mut(&owner_id) {
                    list.retain(|&u| u != uid);
                    if list.is_empty() {
                        self.apc_watcher_by_owner.remove(&owner_id);
                    }
                }
            }
            if !def.on_dynamic_value_change.is_empty() {
                if !self.dvc_watcher_uids.is_empty() {
                    self.dvc_watcher_uids.retain(|&u| u != uid);
                }
                for w in def.on_dynamic_value_change.iter() {
                    if let Some(list) = self.dvc_watcher_by_key.get_mut(&w.key_hash) {
                        list.retain(|&u| u != uid);
                        if list.is_empty() {
                            self.dvc_watcher_by_key.remove(&w.key_hash);
                        }
                    }
                }
            }
            if !def.on_elation_point_change.is_empty() && !self.epc_watcher_uids.is_empty() {
                self.epc_watcher_uids.retain(|&u| u != uid);
            }
        } else {
            if !self.apc_watcher_uids.is_empty() {
                self.apc_watcher_uids.retain(|&u| u != uid);
            }
            if let Some(list) = self.apc_watcher_by_owner.get_mut(&owner_id) {
                list.retain(|&u| u != uid);
                if list.is_empty() {
                    self.apc_watcher_by_owner.remove(&owner_id);
                }
            }
            if !self.dvc_watcher_uids.is_empty() {
                self.dvc_watcher_uids.retain(|&u| u != uid);
                self.dvc_watcher_by_key.retain(|_, list| {
                    list.retain(|&u| u != uid);
                    !list.is_empty()
                });
            }
            if !self.epc_watcher_uids.is_empty() {
                self.epc_watcher_uids.retain(|&u| u != uid);
            }
        }
        if owner_slot != u16::MAX {
            self.by_owner[owner_slot as usize].retain(|&u| u != uid);
        }
        if had_props && owner_slot != u16::MAX {
            let list = &mut self.owner_prop_uids[owner_slot as usize];
            if let Some(pos) = list.iter().position(|&u| u == uid) {
                list.swap_remove(pos);
            }
        }
        if let Some(by_name) = self.by_owner_name.get_mut(&owner_id) {
            if let Some(list) = by_name.get_mut(&mod_name) {
                list.retain(|&u| u != uid);
                if list.is_empty() {
                    by_name.remove(&mod_name);
                }
            }
        }
        if had_stat_props || had_def {
            let had_mute_speed = removed_flags
                .as_ref()
                .is_some_and(|fls| fls.contains("MuteSpeed"));
            self.invalidate_stat_cache_ex(&owner_id, had_view_props || had_mute_speed || had_def);
        } else if had_props || removed_flags.is_some() {
            self.bump_stat_epoch_for_owner(&owner_id);
        }

        // Cascade DependencyOnRemove if no other instance of mod_name remains on owner
        if !self.has_modifier(&owner_id, &mod_name, None) {
            let dep_uids =
                self.collect_dependency_on_remove_uids(&owner_id, &mod_name, uid, false);
            for du in dep_uids {
                self.destroy_modifier_inner(bundle, du, destroyed_uids);
            }
        }
    }

    pub fn remove_modifier(
        &mut self,
        bundle: &CompiledAbilityBundle,
        owner_id: &str,
        mod_name: &str,
        caster_id: Option<&str>,
        only_remove_caster_added: bool,
    ) -> usize {
        let targets: Vec<u64> = self
            .get_owner_modifier_uids(owner_id, Some(mod_name))
            .into_iter()
            .filter(|&u| {
                !only_remove_caster_added
                    || caster_id.is_none()
                    || self
                        .by_uid
                        .get(&u)
                        .is_some_and(|m| Some(m.caster_id.as_str()) == caster_id)
            })
            .collect();
        let count = targets.len();
        for uid in targets {
            self.destroy_modifier(bundle, uid);
        }
        count
    }

    pub fn destroy_all_for_entity(&mut self, bundle: &CompiledAbilityBundle, owner_id: &str) {
        let own_uids = self.get_owner_modifier_uids(owner_id, None);
        for uid in own_uids {
            self.destroy_modifier(bundle, uid);
        }
        let caster_bound: Vec<u64> = self
            .by_uid
            .values()
            .filter(|m| {
                !m.destroyed
                    && m.caster_id == owner_id
                    && m.behavior_flags.contains("RemoveWhenCasterDead")
            })
            .map(|m| m.uid)
            .collect();
        for uid in caster_bound {
            self.destroy_modifier(bundle, uid);
        }
    }

    pub fn strip_for_deathrattle(&mut self, bundle: &CompiledAbilityBundle, owner_id: &str) {
        if self.has_behavior_flag(owner_id, "KeepAllModifierOnDeathRattle", None) {
            return;
        }
        let to_strip: Vec<u64> = self
            .get_owner_modifier_uids(owner_id, None)
            .into_iter()
            .filter(|&u| {
                self.by_uid.get(&u).is_some_and(|m| {
                    !m.behavior_flags.contains("KeepOnDeathrattle")
                        && !m.behavior_flags.contains("Deathrattle")
                })
            })
            .collect();
        for uid in to_strip {
            self.destroy_modifier(bundle, uid);
        }
    }

    /// Decay `life_time` for matching `LifeStepMoment` on `actor_id` and return expired UIDs
    /// without destroying them yet (so `BattleWorld` can run full removal lifecycle).
    pub fn collect_expired_life_step(
        &mut self,
        moment: &str,
        actor_id: &str,
        current_turn_id: i64,
    ) -> Vec<u64> {
        if moment == "TurnEnd" {
            if let Some((ref mut ent, ref mut tid)) = self.turn_end_ticked_turn_key {
                if ent.as_str() != actor_id {
                    ent.clear();
                    ent.push_str(actor_id);
                }
                *tid = current_turn_id;
            } else {
                self.turn_end_ticked_turn_key = Some((actor_id.to_string(), current_turn_id));
            }
        }
        let Some(slot) = self.get_owner_id(actor_id) else {
            return Vec::new();
        };
        let uids = &self.by_owner[slot as usize];
        let mut expired = Vec::new();
        for &uid in uids {
            let should_destroy = {
                let Some(m) = self.by_uid.get_mut(&uid) else {
                    continue;
                };
                if m.destroyed {
                    continue;
                }
                let Some(lt) = m.life_time else {
                    continue;
                };
                if lt < 0.0 {
                    continue;
                }
                if !m.life_step_moment.is_empty() && m.life_step_moment != moment {
                    continue;
                }
                if m.owner_id != actor_id {
                    continue;
                }
                if moment == "TurnEnd" && self.skip_turn_end_uids.remove(&uid) {
                    continue;
                }
                let new_lt = lt - 1.0;
                m.life_time = Some(new_lt);
                new_lt <= 0.0
            };
            if should_destroy {
                expired.push(uid);
            }
        }
        expired
    }

    /// Decay `life_time` for matching `LifeStepMoment` on `actor_id` (returns expired UIDs).
    pub fn tick_life_step(
        &mut self,
        bundle: &CompiledAbilityBundle,
        moment: &str,
        actor_id: &str,
        current_turn_id: i64,
    ) -> Vec<u64> {
        let to_destroy = self.collect_expired_life_step(moment, actor_id, current_turn_id);
        let mut expired = Vec::new();
        for uid in to_destroy {
            expired.extend(self.destroy_modifier(bundle, uid));
        }
        expired
    }

    /// Collect and sort all matching callbacks for `event_name` in exact official priority order.
    #[inline]
    pub fn has_event_listeners(&self, event_name: &str, owner_id: Option<&str>) -> bool {
        let hot_ev = crate::vm::ir::hot_event_index(event_name);
        let all_empty = if let Some(hi) = hot_ev {
            self.by_event_hot[hi].is_empty()
        } else {
            self.by_event
                .get(event_name)
                .is_none_or(|v| v.is_empty())
        };
        if all_empty {
            return false;
        }
        let is_listen = event_name.starts_with("OnListen");
        if let (Some(oid), false) = (owner_id, is_listen) {
            if let Some(hi) = hot_ev {
                self.get_owner_id(oid).is_some_and(|s| {
                    self.by_event_owner_hot[hi]
                        .get(&s)
                        .is_some_and(|v| !v.is_empty())
                })
            } else {
                self.by_event_owner
                    .get(event_name)
                    .and_then(|m| m.get(oid))
                    .is_some_and(|v| !v.is_empty())
            }
        } else {
            true
        }
    }

    /// Zero-String-allocation callback collector used on the hot `dispatch_event_ex` path.
    pub fn collect_event_callbacks_compact(
        &self,
        bundle: &CompiledAbilityBundle,
        event_name: &str,
        owner_id: Option<&str>,
        owner_ids: Option<&FxHashSet<String>>,
        param_entity_id: Option<&str>,
        exclude_modifier_uid: Option<u64>,
        already_done: Option<&FxHashSet<(u64, usize)>>,
        entity_positions: Option<&FxHashMap<String, usize>>,
        entities: Option<&[crate::entity::Entity]>,
        need_raw_multi: bool,
    ) -> CompactCallbackList {
        let is_listen = event_name.starts_with("OnListen");
        let is_owner_scoped = owner_id.is_some() && !is_listen;
        let hot_ev = crate::vm::ir::hot_event_index(event_name);
        let Some(uids) = self.event_bucket_slice(event_name, hot_ev, owner_id, is_owner_scoped)
        else {
            return CompactCallbackList::Empty;
        };
        if uids.is_empty() {
            return CompactCallbackList::Empty;
        }

        struct RawEntry {
            extra_bucket: i32,
            priority: i32,
            hostile_caster: u8,
            ent_pos: i64,
            maze_order: i32,
            spawn_order: u64,
            cb_idx: usize,
            mod_uid: u64,
            compiled_tasks: std::sync::Arc<[crate::vm::ir::CompiledTask]>,
            raw_tasks: Option<std::sync::Arc<[serde_json::Value]>>,
        }

        let is_after_attack = event_name == "OnAfterAttack";
        let is_enter_battle = event_name == "OnEnterBattle";
        let is_before_hit_all = event_name == "OnBeforeHitAll";
        let is_listen_create = event_name == "OnListenCharacterCreate";
        let is_trigger_break = event_name == "OnTriggerBreak";

        // Fast path for the common single-listener case: zero heap allocation and no sort.
        if uids.len() == 1 {
            let uid = uids[0];
            let Some(m) = self.by_uid.get(&uid) else {
                return CompactCallbackList::Empty;
            };
            if m.destroyed || m.stats_detached || Some(uid) == exclude_modifier_uid {
                return CompactCallbackList::Empty;
            }
            if is_listen_create && param_entity_id.is_some_and(|pe| m.owner_id == pe) {
                return CompactCallbackList::Empty;
            }
            if is_before_hit_all {
                if let Some(cutoff) = self.active_hit_order_cutoff {
                    if m.spawn_order >= cutoff {
                        return CompactCallbackList::Empty;
                    }
                }
            }
            if is_trigger_break && m.name == "TriggerStanceCountDown_Test" {
                return CompactCallbackList::Empty;
            }
            if is_owner_scoped && Some(m.owner_id.as_str()) != owner_id {
                return CompactCallbackList::Empty;
            }
            if let Some(oset) = owner_ids {
                if !is_listen && !oset.contains(&m.owner_id) {
                    return CompactCallbackList::Empty;
                }
            }
            let Some(def) = bundle.lookup_instance_modifier(
                m.def_id,
                &m.name,
                &m.reference_mod_name,
                &m.ability_name,
            ) else {
                return CompactCallbackList::Empty;
            };
            let cbs: &[crate::vm::ir::CallbackDef] = if let Some(hi) = hot_ev {
                let Some(slice) = def.hot_callbacks[hi].as_deref() else {
                    return CompactCallbackList::Empty;
                };
                slice
            } else {
                let Some(vec) = def.callbacks_by_event.get(event_name) else {
                    return CompactCallbackList::Empty;
                };
                vec.as_slice()
            };
            if cbs.is_empty() {
                return CompactCallbackList::Empty;
            }
            if cbs.len() == 1 {
                let cb = &cbs[0];
                if already_done.is_some_and(|ad| ad.contains(&(uid, cb.cb_idx))) {
                    return CompactCallbackList::Empty;
                }
                let raw_tasks = if need_raw_multi && cb.tasks.len() >= 2 {
                    Some(std::sync::Arc::clone(&cb.tasks))
                } else {
                    None
                };
                return CompactCallbackList::One(CompactCallbackRef {
                    priority: cb.priority,
                    spawn_order: m.spawn_order,
                    cb_idx: cb.cb_idx,
                    mod_uid: uid,
                    compiled_tasks: std::sync::Arc::clone(&cb.compiled_tasks),
                    raw_tasks,
                });
            }
        }

        let mut raw: Vec<RawEntry> = Vec::with_capacity(uids.len());
        for &uid in uids {
            let Some(m) = self.by_uid.get(&uid) else {
                continue;
            };
            if m.destroyed || m.stats_detached || Some(uid) == exclude_modifier_uid {
                continue;
            }
            if is_listen_create && param_entity_id.is_some_and(|pe| m.owner_id == pe) {
                continue;
            }
            if is_before_hit_all {
                if let Some(cutoff) = self.active_hit_order_cutoff {
                    if m.spawn_order >= cutoff {
                        continue;
                    }
                }
            }
            if is_trigger_break && m.name == "TriggerStanceCountDown_Test" {
                continue;
            }
            if is_owner_scoped && Some(m.owner_id.as_str()) != owner_id {
                continue;
            }
            if let Some(oset) = owner_ids {
                if !is_listen && !oset.contains(&m.owner_id) {
                    continue;
                }
            }
            let Some(def) = bundle.lookup_instance_modifier(
                m.def_id,
                &m.name,
                &m.reference_mod_name,
                &m.ability_name,
            ) else {
                continue;
            };
            let cbs: &[crate::vm::ir::CallbackDef] = if let Some(hi) = hot_ev {
                let Some(slice) = def.hot_callbacks[hi].as_deref() else {
                    continue;
                };
                slice
            } else {
                let Some(vec) = def.callbacks_by_event.get(event_name) else {
                    continue;
                };
                vec.as_slice()
            };
            if cbs.is_empty() {
                continue;
            }

            let is_ability2 = is_after_attack && m.ability_name.starts_with("Ability2");
            let (ent_pos, maze_order) = if is_enter_battle {
                let pos = if m.owner_id == "__LEVEL__" {
                    -1
                } else {
                    entity_positions
                        .and_then(|ep| ep.get(&m.owner_id).copied())
                        .map(|p| p as i64)
                        .unwrap_or(9999)
                };
                let maze = if m.ability_name.contains("SkillMaze") {
                    1
                } else {
                    0
                };
                (pos, maze)
            } else {
                (0, 0)
            };
            let hostile_caster = if is_after_attack {
                if let Some(ents) = entities {
                    let cid = m.caster_id.as_str();
                    let oid = m.owner_id.as_str();
                    if !cid.is_empty()
                        && cid != "__LEVEL__"
                        && !oid.is_empty()
                        && oid != "__LEVEL__"
                        && oid != "__LIGHT_TEAM__"
                    {
                        let c_enemy = ents.iter().find(|e| e.name == cid).is_some_and(|e| e.is_enemy);
                        let o_ally = ents.iter().find(|e| e.name == oid).is_some_and(|e| !e.is_enemy);
                        if c_enemy && o_ally { 1 } else { 0 }
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };

            for cb in cbs {
                if already_done.is_some_and(|ad| ad.contains(&(uid, cb.cb_idx))) {
                    continue;
                }
                let extra_bucket = if is_ability2 && !cb.has_attack_damage {
                    1
                } else {
                    0
                };
                let raw_tasks = if need_raw_multi && cb.tasks.len() >= 2 {
                    Some(std::sync::Arc::clone(&cb.tasks))
                } else {
                    None
                };
                raw.push(RawEntry {
                    extra_bucket,
                    priority: cb.priority,
                    hostile_caster,
                    ent_pos,
                    maze_order,
                    spawn_order: m.spawn_order,
                    cb_idx: cb.cb_idx,
                    mod_uid: uid,
                    compiled_tasks: std::sync::Arc::clone(&cb.compiled_tasks),
                    raw_tasks,
                });
            }
        }

        if raw.is_empty() {
            return CompactCallbackList::Empty;
        }
        if raw.len() == 1 {
            let e = raw.pop().unwrap();
            return CompactCallbackList::One(CompactCallbackRef {
                priority: e.priority,
                spawn_order: e.spawn_order,
                cb_idx: e.cb_idx,
                mod_uid: e.mod_uid,
                compiled_tasks: e.compiled_tasks,
                raw_tasks: e.raw_tasks,
            });
        }
        if is_after_attack {
            raw.sort_unstable_by_key(|e| {
                (
                    e.extra_bucket,
                    e.priority,
                    e.hostile_caster,
                    e.spawn_order,
                    e.cb_idx,
                )
            });
        } else if is_enter_battle {
            raw.sort_unstable_by_key(|e| {
                (e.priority, e.ent_pos, e.maze_order, e.spawn_order, e.cb_idx)
            });
        } else {
            raw.sort_unstable_by_key(|e| (e.priority, e.spawn_order, e.cb_idx));
        }

        CompactCallbackList::Many(
            raw.into_iter()
                .map(|e| CompactCallbackRef {
                    priority: e.priority,
                    spawn_order: e.spawn_order,
                    cb_idx: e.cb_idx,
                    mod_uid: e.mod_uid,
                    compiled_tasks: e.compiled_tasks,
                    raw_tasks: e.raw_tasks,
                })
                .collect(),
        )
    }

    pub fn collect_event_callbacks(
        &self,
        bundle: &CompiledAbilityBundle,
        event_name: &str,
        owner_id: Option<&str>,
        owner_ids: Option<&FxHashSet<String>>,
        param_entity_id: Option<&str>,
        exclude_modifier_uid: Option<u64>,
        already_done: Option<&FxHashSet<(u64, usize)>>,
        entity_positions: Option<&FxHashMap<String, usize>>,
        entities: Option<&[crate::entity::Entity]>,
    ) -> Vec<DispatchedCallbackRef> {
        let compact = self.collect_event_callbacks_compact(
            bundle,
            event_name,
            owner_id,
            owner_ids,
            param_entity_id,
            exclude_modifier_uid,
            already_done,
            entity_positions,
            entities,
            false,
        );
        let mut out = Vec::with_capacity(compact.len());
        for e in compact {
            if let Some(m) = self.by_uid.get(&e.mod_uid) {
                out.push(DispatchedCallbackRef {
                    priority: e.priority,
                    spawn_order: e.spawn_order,
                    cb_idx: e.cb_idx,
                    mod_uid: e.mod_uid,
                    mod_name: m.name.clone(),
                    owner_id: m.owner_id.clone(),
                    ability_name: m.ability_name.clone(),
                });
            }
        }
        out
    }

    /// Directly restore a live `VmModifierInstance` snapshot (e.g. post-init / post-technique state
    /// exported from Python) without re-triggering `OnCreate` / `OnStack`, while wiring all event
    /// callback indices and stat caches identically.
    pub fn restore_modifier_instance(
        &mut self,
        bundle: &CompiledAbilityBundle,
        mut inst: VmModifierInstance,
    ) -> u64 {
        let uid = if inst.uid == 0 {
            let u = self.next_uid;
            self.next_uid += 1;
            inst.uid = u;
            u
        } else {
            self.next_uid = self.next_uid.max(inst.uid + 1);
            inst.uid
        };
        if inst.spawn_order == 0 {
            inst.spawn_order = self.next_order;
            self.next_order += 1;
        } else {
            self.next_order = self.next_order.max(inst.spawn_order + 1);
        }

        let mut watch_apc = false;
        let mut watch_dvc_keys: Vec<i32> = Vec::new();
        let mut watch_epc = false;
        let owner_slot = if inst.owner_id.is_empty() {
            u16::MAX
        } else {
            self.intern_owner_id(&inst.owner_id)
        };
        inst.owner_slot = owner_slot;
        if let Some(def) = bundle.lookup_instance_modifier(
            inst.def_id,
            &inst.name,
            &inst.reference_mod_name,
            &inst.ability_name,
        ) {
            if inst.status_type.is_empty() {
                inst.status_type = bundle
                    .get_modifier_status_type_for_name(&inst.name, def)
                    .to_string();
            }
            if inst.value_binds.is_empty() {
                inst.value_binds = def.value_binds.clone();
            }
            if inst.dependency_on_remove.is_none() {
                inst.dependency_on_remove = def.dependency_on_remove.clone();
            }
            for ev_name in def.callbacks_by_event.keys() {
                self.register_event_uid(ev_name, &inst.owner_id, owner_slot, uid);
            }
            watch_apc = !def.on_property_change.is_empty();
            if !def.on_dynamic_value_change.is_empty() {
                for w in def.on_dynamic_value_change.iter() {
                    if !watch_dvc_keys.contains(&w.key_hash) {
                        watch_dvc_keys.push(w.key_hash);
                    }
                }
            }
            watch_epc = !def.on_elation_point_change.is_empty();
        }

        let inst_order = inst.spawn_order;
        let owner_id = inst.owner_id.clone();
        let mod_name = inst.name.clone();
        let inst_flags = if inst.behavior_flags.is_empty() {
            None
        } else {
            Some(inst.behavior_flags.clone())
        };
        if mod_name == "OneMorePerTurn" && !owner_id.is_empty() {
            self.one_more_per_turn_owners.insert(owner_id.clone());
        }
        let inst_has_team_block = !inst.destroyed && inst.behavior_flags.contains("TeamBlock");
        let inst_has_props = !inst.destroyed && !inst.properties.is_empty();
        let _ = self.by_uid.insert(uid, inst);
        if inst_has_props {
            self.mark_uid_has_props(&owner_id, uid);
        } else {
            self.unmark_uid_has_props(&owner_id, uid);
        }
        if inst_has_team_block {
            self.record_team_block_uid(uid);
        } else {
            self.remove_team_block_uid(uid);
        }
        if owner_slot != u16::MAX {
            self.by_owner[owner_slot as usize].push(uid);
        }
        self.by_owner_name
            .entry(owner_id.clone())
            .or_default()
            .entry(mod_name)
            .or_default()
            .push(uid);
        if watch_apc {
            Self::insert_watcher_sorted(&self.by_uid, &mut self.apc_watcher_uids, uid, inst_order);
            let owner_list = self.apc_watcher_by_owner.entry(owner_id.clone()).or_default();
            Self::insert_watcher_sorted(&self.by_uid, owner_list, uid, inst_order);
        }
        if !watch_dvc_keys.is_empty() {
            Self::insert_watcher_sorted(&self.by_uid, &mut self.dvc_watcher_uids, uid, inst_order);
            for kh in watch_dvc_keys {
                let key_list = self.dvc_watcher_by_key.entry(kh).or_default();
                Self::insert_watcher_sorted(&self.by_uid, key_list, uid, inst_order);
            }
        }
        if watch_epc {
            Self::insert_watcher_sorted(&self.by_uid, &mut self.epc_watcher_uids, uid, inst_order);
        }
        if let Some(ref fls) = inst_flags {
            self.add_owner_flags(&owner_id, fls);
        } else {
            self.flush_owner_flags_if_dirty(&owner_id);
        }
        self.invalidate_stat_cache(&owner_id);
        uid
    }

    pub fn active_count(&self, owner_id: Option<&str>) -> usize {
        match owner_id {
            Some(oid) => self
                .owner_modifier_uids_slice(oid, None)
                .iter()
                .filter(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
                .count(),
            None => self.by_uid.values().filter(|m| !m.destroyed).count(),
        }
    }

    /// Return all active (non-destroyed) modifier UIDs ordered by `spawn_order`.
    pub fn all_active_uids(&self) -> Vec<u64> {
        let mut pairs: Vec<(u64, u64)> = self
            .by_uid
            .values()
            .filter(|m| !m.destroyed)
            .map(|m| (m.spawn_order, m.uid))
            .collect();
        pairs.sort_unstable_by_key(|&(ord, uid)| (ord, uid));
        pairs.into_iter().map(|(_, uid)| uid).collect()
    }

    fn insert_watcher_sorted(
        by_uid: &ModifierMap,
        list: &mut Vec<u64>,
        uid: u64,
        spawn_order: u64,
    ) {
        if list.contains(&uid) {
            return;
        }
        let pos = list.partition_point(|&u| {
            by_uid
                .get(&u)
                .map_or(false, |m| (m.spawn_order, m.uid) <= (spawn_order, uid))
        });
        list.insert(pos, uid);
    }

    #[inline]
    pub fn has_apc_watchers(&self) -> bool {
        !self.apc_watcher_uids.is_empty()
    }

    #[inline]
    pub fn has_apc_watcher_for_owner(&self, owner_id: &str) -> bool {
        self.apc_watcher_by_owner
            .get(owner_id)
            .is_some_and(|v| !v.is_empty())
    }

    #[inline]
    pub fn has_dvc_watchers(&self) -> bool {
        !self.dvc_watcher_uids.is_empty()
    }

    #[inline]
    pub fn has_dvc_watcher_for_key(&self, key_hash: i32) -> bool {
        self.dvc_watcher_by_key
            .get(&key_hash)
            .is_some_and(|v| !v.is_empty())
    }

    #[inline]
    pub fn has_epc_watchers(&self) -> bool {
        !self.epc_watcher_uids.is_empty()
    }

    #[inline]
    pub(crate) fn apc_watcher_slice(&self) -> &[u64] {
        &self.apc_watcher_uids
    }

    #[inline]
    pub(crate) fn apc_watcher_slice_for_owner(&self, owner_id: &str) -> &[u64] {
        self.apc_watcher_by_owner
            .get(owner_id)
            .map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub(crate) fn dvc_watcher_slice_for_key(&self, key_hash: i32) -> &[u64] {
        self.dvc_watcher_by_key
            .get(&key_hash)
            .map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub(crate) fn epc_watcher_slice(&self) -> &[u64] {
        &self.epc_watcher_uids
    }

    fn collect_sorted_watchers(&self, list: &[u64]) -> Vec<u64> {
        list.iter()
            .copied()
            .filter(|u| self.by_uid.get(u).is_some_and(|m| !m.destroyed))
            .collect()
    }

    pub fn apc_watcher_uids(&self) -> Vec<u64> {
        self.collect_sorted_watchers(&self.apc_watcher_uids)
    }

    pub fn dvc_watcher_uids(&self) -> Vec<u64> {
        self.collect_sorted_watchers(&self.dvc_watcher_uids)
    }

    pub fn epc_watcher_uids(&self) -> Vec<u64> {
        self.collect_sorted_watchers(&self.epc_watcher_uids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bundle() -> CompiledAbilityBundle {
        let mut b = CompiledAbilityBundle::new();
        b.load_ability_json(
            "Ab_Core",
            r#"{
                "Modifiers": {
                    "M_Buff": {
                        "Stacking": "Stack",
                        "MaxLayer": {"FixedValue": {"Value": 3}},
                        "LifeTime": {"FixedValue": {"Value": 2}},
                        "LifeStepMoment": "TurnEnd",
                        "Properties": {
                            "AttackAddedRatio": {"FixedValue": {"Value": 0.2}}
                        },
                        "_CallbackList": [
                            {"Event": "OnBeforeHitAll", "Priority": -80, "CallbackConfig": []}
                        ]
                    },
                    "M_Early": {
                        "Stacking": "Unique",
                        "_CallbackList": [
                            {"Event": "OnBeforeHitAll", "Priority": -92, "CallbackConfig": []}
                        ]
                    },
                    "M_DepChild": {
                        "Stacking": "Unique",
                        "AdditionConfig": {
                            "DependencyOnAdd": {"DependentModifier": "M_Buff"},
                            "DependencyOnRemove": {"DependentModifier": "M_Buff"}
                        }
                    },
                    "M_EnemyDefDown": {
                        "Stacking": "Replace",
                        "StatusType": "Debuff",
                        "Properties": {
                            "DefenceAddedRatio": {"FixedValue": {"Value": -0.25}}
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        b.load_ability_json(
            "Ability23001_LC",
            r#"{
                "Modifiers": {
                    "M_LC_Debuff": {
                        "Stacking": "Unique",
                        "_CallbackList": [
                            {"Event": "OnAfterAttack", "Priority": 0, "CallbackConfig": []}
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        b.load_ability_json(
            "Ab_SuperBreak",
            r#"{
                "Modifiers": {
                    "M_SuperBreak": {
                        "Stacking": "Unique",
                        "_CallbackList": [
                            {"Event": "OnAfterAttack", "Priority": 100, "CallbackConfig": [
                                {"$type": "RPG.GameCore.DamageByAttackProperty"}
                            ]}
                        ]
                    }
                }
            }"#,
        )
        .unwrap();
        b
    }

    #[test]
    fn test_stacking_convert_isolation_and_dependency_cascade() {
        let bundle = sample_bundle();
        let mut eng = ModifierEngine::new();

        // DependencyOnAdd blocks M_DepChild before M_Buff exists
        assert!(eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "DPS",
                    caster_id: "DPS",
                    mod_name: "M_DepChild",
                    ability_name: "Ab_Core",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .is_none());

        // Add M_Buff twice -> stacks to 2
        let o1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "DPS",
                    caster_id: "Sup",
                    mod_name: "M_Buff",
                    ability_name: "Ab_Core",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(o1.is_new);
        let o2 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "DPS",
                    caster_id: "Sup",
                    mod_name: "M_Buff",
                    ability_name: "Ab_Core",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(!o2.is_new);
        assert_eq!(eng.get_modifier(o1.uid).unwrap().layer, 2);

        // Now DependencyOnAdd succeeds
        let child = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "DPS",
                    caster_id: "Sup",
                    mod_name: "M_DepChild",
                    ability_name: "Ab_Core",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(eng.has_modifier("DPS", "M_DepChild", None));

        // Stack SpeedConvert -> included in normal query, excluded when exclude_transfers=true
        eng.stack_property(o1.uid, "SpeedConvert", 12.0, true, false);
        assert_eq!(
            eng.get_stat_sums("DPS", StatType::Speed, false, None, false),
            (12.0, 0.0)
        );
        assert_eq!(
            eng.get_stat_sums("DPS", StatType::Speed, true, None, false),
            (0.0, 0.0)
        );

        // Enemy DefenceAddedRatio=-0.25 maps to DEF_SHRED=+0.25 (debuff, never buff)
        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "Boss",
                caster_id: "Sup",
                mod_name: "M_EnemyDefDown",
                ability_name: "Ab_Core",
                ..Default::default()
            },
            |_| 0.0,
        );
        assert_eq!(
            eng.get_stat_sums("Boss", StatType::DefShred, false, Some(StatusCategory::Debuff), true),
            (0.25, 0.0)
        );
        assert_eq!(
            eng.get_stat_sums("Boss", StatType::DefShred, false, Some(StatusCategory::Buff), true),
            (0.0, 0.0)
        );

        // Destroy M_Buff -> M_DepChild cascades away via DependencyOnRemove
        let destroyed = eng.destroy_modifier(&bundle, o1.uid);
        assert!(destroyed.contains(&o1.uid));
        assert!(destroyed.contains(&child.uid));
        assert!(!eng.has_modifier("DPS", "M_DepChild", None));
    }

    #[test]
    fn test_priority_and_on_after_attack_ordering() {
        let bundle = sample_bundle();
        let mut eng = ModifierEngine::new();

        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "DPS",
                caster_id: "DPS",
                mod_name: "M_Buff",
                ability_name: "Ab_Core",
                ..Default::default()
            },
            |_| 0.0,
        );
        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "DPS",
                caster_id: "DPS",
                mod_name: "M_Early",
                ability_name: "Ab_Core",
                ..Default::default()
            },
            |_| 0.0,
        );

        let cbs = eng.collect_event_callbacks(
            &bundle,
            "OnBeforeHitAll",
            Some("DPS"),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(cbs.len(), 2);
        assert_eq!(cbs[0].mod_name, "M_Early"); // Priority -92 before -80
        assert_eq!(cbs[1].mod_name, "M_Buff");

        // OnAfterAttack: non-direct-damage Light Cone (Ability2*, Priority 0) runs AFTER SuperBreak (Priority 100)
        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "DPS",
                caster_id: "DPS",
                mod_name: "M_LC_Debuff",
                ability_name: "Ability23001_LC",
                ..Default::default()
            },
            |_| 0.0,
        );
        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "DPS",
                caster_id: "DPS",
                mod_name: "M_SuperBreak",
                ability_name: "Ab_SuperBreak",
                ..Default::default()
            },
            |_| 0.0,
        );
        let after = eng.collect_event_callbacks(
            &bundle,
            "OnAfterAttack",
            Some("DPS"),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].mod_name, "M_SuperBreak");
        assert_eq!(after[1].mod_name, "M_LC_Debuff");
        assert_eq!(
            eng.owner_modifier_uids_slice("DPS", Some("M_SuperBreak"))
                .iter()
                .copied()
                .filter(|u| eng.get_modifier(*u).is_some())
                .collect::<Vec<_>>(),
            eng.get_owner_modifier_uids("DPS", Some("M_SuperBreak"))
        );
        assert_eq!(
            eng.owner_modifier_uids_slice("DPS", None)
                .iter()
                .copied()
                .filter(|u| eng.get_modifier(*u).is_some())
                .collect::<Vec<_>>(),
            eng.get_owner_modifier_uids("DPS", None)
        );
        let after_compact = eng.collect_event_callbacks_compact(
            &bundle,
            "OnAfterAttack",
            Some("DPS"),
            None,
            None,
            None,
            None,
            None,
            None,
            false,
        );
        assert_eq!(
            after_compact.iter().map(|c| (c.mod_uid, c.cb_idx, c.priority)).collect::<Vec<_>>(),
            after.iter().map(|c| (c.mod_uid, c.cb_idx, c.priority)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_behavior_flag_cache_and_get_modifier_mut_soundness() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Flags",
                r#"{
                    "Modifiers": {
                        "M_Flagged": {
                            "Stacking": "Multiple",
                            "BehaviorFlagList": ["MuteSpeed", "BlockDamage"]
                        },
                        "M_Flagged2": {
                            "Stacking": "Unique",
                            "BehaviorFlagList": ["MuteSpeed"]
                        },
                        "M_Plain": {
                            "Stacking": "Unique"
                        }
                    }
                }"#,
            )
            .unwrap();

        let mut eng = ModifierEngine::new();
        assert!(!eng.has_behavior_flag("A", "MuteSpeed", None));

        let o1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "A",
                    caster_id: "C1",
                    mod_name: "M_Flagged",
                    ability_name: "Ab_Flags",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let o2 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "A",
                    caster_id: "C2",
                    mod_name: "M_Flagged2",
                    ability_name: "Ab_Flags",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let o_plain = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "A",
                    caster_id: "C1",
                    mod_name: "M_Plain",
                    ability_name: "Ab_Flags",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();

        assert!(eng.has_behavior_flag("A", "MuteSpeed", None));
        assert!(eng.has_behavior_flag("A", "BlockDamage", None));
        assert!(!eng.has_behavior_flag("A", "Deathrattle", None));

        let mut cf = FxHashSet::default();
        cf.insert("C1".to_string());
        assert!(eng.has_behavior_flag("A", "BlockDamage", Some(&cf)));
        let mut cf2 = FxHashSet::default();
        cf2.insert("C2".to_string());
        assert!(!eng.has_behavior_flag("A", "BlockDamage", Some(&cf2)));

        // Direct mutation via get_modifier_mut invalidates cache soundly
        eng.get_modifier_mut(o_plain.uid)
            .unwrap()
            .behavior_flags
            .insert("Deathrattle".to_string());
        assert!(eng.has_behavior_flag("A", "Deathrattle", None));

        // Same-owner sub_modifier_links cascade keeps counts exact
        eng.record_sub_modifier_link(o1.uid, "A".to_string(), "M_Flagged2".to_string(), o2.uid);
        eng.destroy_modifier(&bundle, o1.uid);
        assert!(!eng.has_behavior_flag("A", "MuteSpeed", None));
        assert!(!eng.has_behavior_flag("A", "BlockDamage", None));
        assert!(eng.has_behavior_flag("A", "Deathrattle", None));

        // Removing the directly mutated modifier clears Deathrattle
        eng.destroy_modifier(&bundle, o_plain.uid);
        assert!(!eng.has_behavior_flag("A", "Deathrattle", None));
        assert!(eng.owner_flag_counts.get("A").is_none());
        assert_eq!(eng.owner_flag_bits[eng.get_owner_id("A").unwrap() as usize], 0);
    }

    #[test]
    fn test_behavior_flag_bitmask_and_non_bitmask_fallback() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Bitmask",
                r#"{
                    "Modifiers": {
                        "M_CC1": {
                            "Stacking": "Multiple",
                            "BehaviorFlagList": ["Stun", "Freeze", "MuteSpeed", "CustomRareFlagX"]
                        },
                        "M_CC2": {
                            "Stacking": "Unique",
                            "BehaviorFlagList": ["Stun", "Entanglement", "Imprisonment", "Control", "CannotAction", "Dead", "Limbo"]
                        }
                    }
                }"#,
            )
            .unwrap();

        let mut eng = ModifierEngine::new();
        assert_ne!(behavior_flag_bit("MuteSpeed"), 0);
        assert_ne!(behavior_flag_bit("Stun"), 0);
        assert_ne!(behavior_flag_bit("Freeze"), 0);
        assert_ne!(behavior_flag_bit("Entanglement"), 0);
        assert_ne!(behavior_flag_bit("Imprisonment"), 0);
        assert_ne!(behavior_flag_bit("Control"), 0);
        assert_ne!(behavior_flag_bit("CannotAction"), 0);
        assert_ne!(behavior_flag_bit("Dead"), 0);
        assert_ne!(behavior_flag_bit("Limbo"), 0);
        assert_eq!(behavior_flag_bit("CustomRareFlagX"), 0);

        let o1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "C1",
                    mod_name: "M_CC1",
                    ability_name: "Ab_Bitmask",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let o2 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "C1",
                    mod_name: "M_CC2",
                    ability_name: "Ab_Bitmask",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();

        for fl in [
            "Stun",
            "Freeze",
            "MuteSpeed",
            "Entanglement",
            "Imprisonment",
            "Control",
            "CannotAction",
            "Dead",
            "Limbo",
            "CustomRareFlagX",
        ] {
            assert!(eng.has_behavior_flag("E1", fl, None), "expected flag {fl}");
        }
        assert!(!eng.has_behavior_flag("E1", "DisableAction", None));

        // Destroying M_CC1 clears Freeze/MuteSpeed/CustomRareFlagX but keeps shared Stun and M_CC2 flags
        eng.destroy_modifier(&bundle, o1.uid);
        assert!(eng.has_behavior_flag("E1", "Stun", None));
        assert!(eng.has_behavior_flag("E1", "Limbo", None));
        assert!(!eng.has_behavior_flag("E1", "Freeze", None));
        assert!(!eng.has_behavior_flag("E1", "MuteSpeed", None));
        assert!(!eng.has_behavior_flag("E1", "CustomRareFlagX", None));

        // Destroying M_CC2 clears all remaining bits and removes both map entries
        eng.destroy_modifier(&bundle, o2.uid);
        assert!(!eng.has_behavior_flag("E1", "Stun", None));
        assert_eq!(eng.owner_flag_bits[eng.get_owner_id("E1").unwrap() as usize], 0);
        assert!(eng.owner_flag_counts.get("E1").is_none());
    }

    #[test]
    fn test_get_modifier_mut_preserving_flags_soundness() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Preserving",
                r#"{
                    "Modifiers": {
                        "M_Flag": {
                            "Stacking": "Multiple",
                            "BehaviorFlagList": ["MuteSpeed", "Stun"]
                        }
                    }
                }"#,
            )
            .unwrap();

        let mut eng = ModifierEngine::new();
        let o = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "C1",
                    mod_name: "M_Flag",
                    ability_name: "Ab_Preserving",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();

        let bits_before = eng.get_owner_id("E1").map(|s| eng.owner_flag_bits[s as usize]);
        assert_ne!(bits_before, None);
        assert!(eng.owner_flags_dirty.is_empty());

        // Non-flag mutation keeps owner_flags_dirty empty and bitmask intact
        {
            let m = eng.get_modifier_mut_preserving_flags(o.uid).unwrap();
            m.dynamic_values.insert(12345, 9.0);
            m.shield_value = 100.0;
        }
        assert!(eng.owner_flags_dirty.is_empty());
        assert_eq!(eng.get_owner_id("E1").map(|s| eng.owner_flag_bits[s as usize]), bits_before);
        assert!(eng.has_behavior_flag("E1", "MuteSpeed", None));
        assert!(eng.has_behavior_flag("E1", "Stun", None));
        assert!(!eng.has_behavior_flag("E1", "Freeze", None));

        // get_modifier_mut marks dirty and rebuilds cleanly when flags change
        eng.get_modifier_mut(o.uid)
            .unwrap()
            .behavior_flags
            .insert("Freeze".to_string());
        assert!(eng.owner_flags_dirty.contains("E1"));
        assert!(eng.has_behavior_flag("E1", "Freeze", None));
        assert!(eng.has_behavior_flag("E1", "MuteSpeed", None));
    }

    #[test]
    fn test_team_block_count_lifecycle() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_TB",
                r#"{
                    "Modifiers": {
                        "M_TB": {
                            "Stacking": "Multiple",
                            "BehaviorFlagList": ["TeamBlock"]
                        },
                        "M_Normal": {
                            "Stacking": "Multiple",
                            "BehaviorFlagList": ["MuteSpeed"]
                        }
                    }
                }"#,
            )
            .unwrap();

        let mut eng = ModifierEngine::new();
        assert_eq!(eng.team_block_count, 0);

        let n1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "C1",
                    mod_name: "M_Normal",
                    ability_name: "Ab_TB",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert_eq!(eng.team_block_count, 0);

        let tb1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "C1",
                    mod_name: "M_TB",
                    ability_name: "Ab_TB",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert_eq!(eng.team_block_count, 1);

        let tb2 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E2",
                    caster_id: "C1",
                    mod_name: "M_TB",
                    ability_name: "Ab_TB",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert_eq!(eng.team_block_count, 2);

        // Cascade destroy decrements exact count
        eng.record_sub_modifier_link(n1.uid, "E2".to_string(), "M_TB".to_string(), tb2.uid);
        eng.destroy_modifier(&bundle, n1.uid);
        assert_eq!(eng.team_block_count, 1);

        // Destroying remaining TeamBlock hits 0
        eng.destroy_modifier(&bundle, tb1.uid);
        assert_eq!(eng.team_block_count, 0);

        // restore_modifier_instance increments on new and keeps exact on overwrite
        let mut snap = VmModifierInstance {
            uid: 99,
            spawn_order: 99,
            def_id: u32::MAX,
            owner_slot: u16::MAX,
            name: "M_TB".to_string(),
            caster_id: "C1".to_string(),
            owner_id: "E1".to_string(),
            ability_name: "Ab_TB".to_string(),
            reference_mod_name: String::new(),
            layer: 1,
            max_layer: 1,
            life_time: None,
            life_step_moment: "TurnEnd".to_string(),
            stacking: StackingType::Multiple,
            status_type: "Buff".to_string(),
            behavior_flags: ["TeamBlock".to_string()].into_iter().collect(),
            dynamic_values: FxHashMap::default(),
            properties: FxHashMap::default(),
            convert_properties: FxHashMap::default(),
            custom_strings: FxHashMap::default(),
            value_binds: Vec::new(),
            dependency_on_remove: None,
            sub_modifier_links: Vec::new(),
            is_halo: false,
            halo_parent_uid: None,
            range_states: FxHashMap::default(),
            shield_value: 0.0,
            shield_max: 0.0,
            team_block_rate: 1.0,
            team_block_max: 0.0,
            team_block_cur: 0.0,
            team_block_predicate: None,
            single_block_max: 0.0,
            single_block_cur: 0.0,
            saved_toughness_dmg_reduction: None,
            attached_departed: false,
            attached_departed_targets: FxHashSet::default(),
            attached_unselectable: false,
            attached_unselectable_targets: FxHashSet::default(),
            attached_unselectable_team_entries: Vec::new(),
            enabled_negative_hp: false,
            enabled_negative_hp_targets: FxHashSet::default(),
            applied_lock_action_delay: false,
            stacked_weaknesses: FxHashMap::default(),
            weak_resistance_deltas: FxHashMap::default(),
            stacked_status_resistance: FxHashMap::default(),
            disabled_skill_types: FxHashSet::default(),
            allowed_insert_custom_tags: FxHashSet::default(),
            attached_crazy_ai_behaviors: FxHashMap::default(),
            attached_blocked_commands: FxHashMap::default(),
            stacked_red_stance: (0.0, 0),
            destroyed: false,
            stats_detached: false,
            caster_snapshot: None,
        };
        let ruid = eng.restore_modifier_instance(&bundle, snap.clone());
        assert_eq!(ruid, 99);
        assert_eq!(eng.team_block_count, 1);

        // Overwriting same uid keeps count at 1
        eng.restore_modifier_instance(&bundle, snap.clone());
        assert_eq!(eng.team_block_count, 1);

        // Overwriting with non-TeamBlock decrements to 0
        snap.behavior_flags.clear();
        eng.restore_modifier_instance(&bundle, snap);
        assert_eq!(eng.team_block_count, 0);
    }

    #[test]
    fn test_per_owner_stat_cache_invalidation_and_non_stat_props() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Cache",
                r#"{
                    "Modifiers": {
                        "M_Atk": {
                            "Stacking": "Multiple",
                            "Properties": {
                                "AttackAddedRatio": {"FixedValue": {"Value": 0.25}}
                            }
                        },
                        "M_NonStat": {
                            "Stacking": "Multiple",
                            "Properties": {
                                "DirtyHPRatio": {"FixedValue": {"Value": 0.1}}
                            }
                        },
                        "M_Empty": {
                            "Stacking": "Multiple"
                        }
                    }
                }"#,
            )
            .unwrap();

        let mut eng = ModifierEngine::new();
        let a_atk = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "A",
                    caster_id: "A",
                    mod_name: "M_Atk",
                    ability_name: "Ab_Cache",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let b_atk = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "B",
                    caster_id: "B",
                    mod_name: "M_Atk",
                    ability_name: "Ab_Cache",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();

        // Populate caches for A and B
        assert_eq!(eng.get_stat_sums("A", StatType::Atk, false, None, false), (0.0, 0.25));
        assert_eq!(eng.get_stat_sums("B", StatType::Atk, false, None, false), (0.0, 0.25));
        let sa = eng.get_owner_id("A").unwrap() as usize;
        let sb = eng.get_owner_id("B").unwrap() as usize;
        let mask_b_before = eng.stat_cache_by_owner[sb].valid_mask;
        assert_ne!(mask_b_before, 0);

        // Mutating A's stat property invalidates A ONLY; B's cache remains valid
        eng.stack_property(a_atk.uid, "AttackDelta", 100.0, false, false);
        assert_eq!(eng.stat_cache_by_owner[sa].valid_mask, 0);
        assert_eq!(eng.stat_cache_by_owner[sb].valid_mask, mask_b_before);
        assert_eq!(eng.get_stat_sums("A", StatType::Atk, false, None, false), (100.0, 0.25));
        assert_eq!(eng.get_stat_sums_ref("A", StatType::Atk, false, None, false), (100.0, 0.25));

        // Adding empty or non-stat-only modifier on A preserves A's valid stat cache
        let mask_a_before = eng.stat_cache_by_owner[sa].valid_mask;
        assert_ne!(mask_a_before, 0);
        let a_empty = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "A",
                    caster_id: "A",
                    mod_name: "M_Empty",
                    ability_name: "Ab_Cache",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let a_nonstat = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "A",
                    caster_id: "A",
                    mod_name: "M_NonStat",
                    ability_name: "Ab_Cache",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert_eq!(eng.stat_cache_by_owner[sa].valid_mask, mask_a_before);

        // Refreshing a stat property with the identical bit-pattern also keeps cache valid
        eng.stack_property(a_atk.uid, "AttackDelta", 100.0, false, true);
        assert_eq!(eng.stat_cache_by_owner[sa].valid_mask, mask_a_before);

        // Destroying non-stat modifier preserves A's cache; destroying B's stat mod invalidates B only
        eng.destroy_modifier(&bundle, a_empty.uid);
        eng.destroy_modifier(&bundle, a_nonstat.uid);
        assert_eq!(eng.stat_cache_by_owner[sa].valid_mask, mask_a_before);

        eng.destroy_modifier(&bundle, b_atk.uid);
        assert_eq!(eng.stat_cache_by_owner[sb].valid_mask, 0);
        assert_eq!(eng.stat_cache_by_owner[sa].valid_mask, mask_a_before);
        assert_eq!(eng.get_stat_sums("B", StatType::Atk, false, None, false), (0.0, 0.0));
        assert_eq!(eng.get_stat_sums("A", StatType::Atk, false, None, false), (100.0, 0.25));
    }

    #[test]
    fn test_watcher_indices_sorted_deduped_and_cleaned() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Watch",
                r#"{
                    "Modifiers": {
                        "M_APC": {
                            "Stacking": "Multiple",
                            "OnAbilityPropertyChange": [
                                {"Property": "Speed", "Ranges": [{"Min": 100, "Max": 200}]}
                            ]
                        },
                        "M_DVC": {
                            "Stacking": "Multiple",
                            "OnDynamicValueChange": [
                                {"Key": {"Hash": 42}, "Ranges": [{"Min": 1, "Max": 5}]},
                                {"Key": {"Hash": 42}, "Ranges": [{"Min": 6, "Max": 10}]},
                                {"Key": {"Hash": 99}, "Ranges": [{"Min": 0, "Max": 2}]}
                            ]
                        },
                        "M_EPC": {
                            "Stacking": "Multiple",
                            "OnElationPointChange": [
                                {"Min": 1, "Max": 10}
                            ]
                        }
                    }
                }"#,
            )
            .unwrap();

        let mut eng = ModifierEngine::new();
        let a1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "E1",
                    mod_name: "M_APC",
                    ability_name: "Ab_Watch",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let d1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "E1",
                    caster_id: "E1",
                    mod_name: "M_DVC",
                    ability_name: "Ab_Watch",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(eng.has_apc_watcher_for_owner("E1"));
        assert!(!eng.has_apc_watcher_for_owner("E2"));
        assert_eq!(eng.dvc_watcher_slice_for_key(42), &[d1.uid]);
        assert_eq!(eng.dvc_watcher_slice_for_key(99), &[d1.uid]);
        assert!(eng.dvc_watcher_slice_for_key(123).is_empty());

        // Restore two out-of-order APC watchers (spawn_order 100 then 50) after a1 (spawn_order 1)
        let make_inst = |uid: u64, spawn_order: u64| VmModifierInstance {
            uid,
            spawn_order,
            def_id: u32::MAX,
            owner_slot: u16::MAX,
            name: "M_APC".to_string(),
            caster_id: "E1".to_string(),
            owner_id: "E1".to_string(),
            ability_name: "Ab_Watch".to_string(),
            reference_mod_name: String::new(),
            layer: 1,
            max_layer: 1,
            life_time: None,
            life_step_moment: "TurnEnd".to_string(),
            stacking: StackingType::Multiple,
            status_type: String::new(),
            behavior_flags: FxHashSet::default(),
            dynamic_values: FxHashMap::default(),
            properties: FxHashMap::default(),
            convert_properties: FxHashMap::default(),
            custom_strings: FxHashMap::default(),
            value_binds: Vec::new(),
            dependency_on_remove: None,
            sub_modifier_links: Vec::new(),
            is_halo: false,
            halo_parent_uid: None,
            range_states: FxHashMap::default(),
            shield_value: 0.0,
            shield_max: 0.0,
            team_block_rate: 1.0,
            team_block_max: 0.0,
            team_block_cur: 0.0,
            team_block_predicate: None,
            single_block_max: 0.0,
            single_block_cur: 0.0,
            saved_toughness_dmg_reduction: None,
            attached_departed: false,
            attached_departed_targets: FxHashSet::default(),
            attached_unselectable: false,
            attached_unselectable_targets: FxHashSet::default(),
            attached_unselectable_team_entries: Vec::new(),
            enabled_negative_hp: false,
            enabled_negative_hp_targets: FxHashSet::default(),
            applied_lock_action_delay: false,
            stacked_weaknesses: FxHashMap::default(),
            weak_resistance_deltas: FxHashMap::default(),
            stacked_status_resistance: FxHashMap::default(),
            disabled_skill_types: FxHashSet::default(),
            allowed_insert_custom_tags: FxHashSet::default(),
            attached_crazy_ai_behaviors: FxHashMap::default(),
            attached_blocked_commands: FxHashMap::default(),
            stacked_red_stance: (0.0, 0),
            destroyed: false,
            stats_detached: false,
            caster_snapshot: None,
        };
        let late_uid = eng.restore_modifier_instance(&bundle, make_inst(501, 100));
        let mid_uid = eng.restore_modifier_instance(&bundle, make_inst(500, 50));
        assert_eq!(eng.apc_watcher_slice_for_owner("E1"), &[a1.uid, mid_uid, late_uid]);
        assert_eq!(eng.apc_watcher_uids(), vec![a1.uid, mid_uid, late_uid]);

        eng.destroy_modifier(&bundle, d1.uid);
        assert!(!eng.has_dvc_watcher_for_key(42));
        assert!(!eng.has_dvc_watcher_for_key(99));
        assert!(!eng.has_dvc_watchers());

        eng.destroy_modifier(&bundle, late_uid);
        eng.destroy_modifier(&bundle, mid_uid);
        eng.destroy_modifier(&bundle, a1.uid);
        assert!(!eng.has_apc_watcher_for_owner("E1"));
        assert!(!eng.has_apc_watchers());
    }

    #[test]
    fn test_owner_prop_uids_index_lifecycle() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_PropIdx",
                &serde_json::json!({
                    "Name": "Ab_PropIdx",
                    "Modifiers": {
                        "M_Empty": { "Stacking": "Multiple" },
                        "M_Static": {
                            "Stacking": "ReplaceByCaster",
                            "Properties": { "BaseDamageMultiRatio": 1.25 }
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        let mut eng = ModifierEngine::new();
        let e1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero",
                    caster_id: "Hero",
                    mod_name: "M_Empty",
                    ability_name: "Ab_PropIdx",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(eng.owner_prop_uids_slice("Hero").is_empty());

        let s1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero",
                    caster_id: "Hero",
                    mod_name: "M_Static",
                    ability_name: "Ab_PropIdx",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert_eq!(eng.owner_prop_uids_slice("Hero"), &[s1.uid]);
        assert!((eng.get_base_damage_multi_ratio("Hero") - 1.25).abs() < 1e-12);

        eng.stack_property(e1.uid, "BreakDamageExtraAddedRatio", 0.3, false, false);
        assert_eq!(eng.owner_prop_uids_slice("Hero").len(), 2);
        assert!((eng.get_modifier_property_sum("Hero", "BreakDamageExtraAddedRatio") - 0.3).abs() < 1e-12);

        // Transient dip take & restore
        let (oid, props, conv) = eng.take_modifier_props_for_transient_dip(s1.uid).unwrap();
        assert_eq!(oid, "Hero");
        assert!((eng.get_base_damage_multi_ratio("Hero") - 1.0).abs() < 1e-12);
        assert_eq!(eng.owner_prop_uids_slice("Hero"), &[e1.uid]);
        eng.restore_modifier_props_after_transient_dip(s1.uid, props, conv);
        assert!((eng.get_base_damage_multi_ratio("Hero") - 1.25).abs() < 1e-12);
        assert_eq!(eng.owner_prop_uids_slice("Hero").len(), 2);

        // Reset on stack clears dynamic properties on M_Empty
        eng.reset_properties_for_on_stack(&bundle, e1.uid, |_| 0.0);
        assert_eq!(eng.owner_prop_uids_slice("Hero"), &[s1.uid]);
        assert_eq!(eng.get_modifier_property_sum("Hero", "BreakDamageExtraAddedRatio"), 0.0);

        // Destroy cleans up index
        eng.destroy_modifier(&bundle, s1.uid);
        assert!(eng.owner_prop_uids_slice("Hero").is_empty());
        assert!((eng.get_base_damage_multi_ratio("Hero") - 1.0).abs() < 1e-12);
    }

    #[test]
    fn test_per_owner_stat_epoch_isolation_and_global_bump() {
        let mut eng = ModifierEngine::default();
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Ep",
                r#"{"Modifiers":{"M_Spd":{"Properties":{"SpeedDelta":10}}}}"#,
            )
            .unwrap();
        let b0 = eng.owner_stat_epoch("AllyB");
        let a_inst = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "AllyA",
                    caster_id: "AllyA",
                    mod_name: "M_Spd",
                    ability_name: "Ab_Ep",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let a1 = eng.owner_stat_epoch("AllyA");
        assert!(a1 > b0);
        assert_eq!(eng.owner_stat_epoch("AllyB"), b0);

        eng.stack_property(a_inst.uid, "SpeedDelta", 5.0, false, false);
        assert!(eng.owner_stat_epoch("AllyA") > a1);
        assert_eq!(eng.owner_stat_epoch("AllyB"), b0);

        let e1 = eng.entity_stat_epoch;
        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "__LEVEL__",
                caster_id: "__LEVEL__",
                mod_name: "M_Spd",
                ability_name: "Ab_Ep",
                ..Default::default()
            },
            |_| 0.0,
        );
        assert_eq!(eng.owner_stat_epoch("AllyB"), b0);
        assert_eq!(eng.entity_stat_epoch, e1);

        eng.invalidate_stat_cache("");
        assert!(eng.entity_stat_epoch > e1);
        assert!(eng.owner_stat_epoch("AllyB") > b0);
    }

    #[test]
    fn test_view_stat_epoch_ignores_non_view_props_and_tracks_speed_hp_mute_speed() {
        let mut eng = ModifierEngine::default();
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_View",
                r#"{"Modifiers":{
                    "M_Dmg":{"Properties":{"AllDamageTypeAddedRatio":0.5,"CriticalDamageBase":0.2}},
                    "M_Spd":{"Properties":{"SpeedDelta":10}},
                    "M_HP":{"Properties":{"HPAddedRatio":0.2}},
                    "M_Mute":{"BehaviorFlagList":["MuteSpeed"]}
                }}"#,
            )
            .unwrap();
        let v0 = eng.view_stat_epoch;
        let dmg_out = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero",
                    caster_id: "Hero",
                    mod_name: "M_Dmg",
                    ability_name: "Ab_View",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert_eq!(eng.view_stat_epoch, v0);
        eng.stack_property(dmg_out.uid, "AllDamageTypeAddedRatio", 0.1, false, false);
        assert_eq!(eng.view_stat_epoch, v0);
        eng.destroy_modifier(&bundle, dmg_out.uid);
        assert_eq!(eng.view_stat_epoch, v0);

        let spd_out = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero",
                    caster_id: "Hero",
                    mod_name: "M_Spd",
                    ability_name: "Ab_View",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(eng.view_stat_epoch > v0);
        let v1 = eng.view_stat_epoch;

        eng.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: "Hero",
                caster_id: "Hero",
                mod_name: "M_HP",
                ability_name: "Ab_View",
                ..Default::default()
            },
            |_| 0.0,
        );
        assert!(eng.view_stat_epoch > v1);
        let v2 = eng.view_stat_epoch;

        let mute_out = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero",
                    caster_id: "Hero",
                    mod_name: "M_Mute",
                    ability_name: "Ab_View",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        assert!(eng.view_stat_epoch > v2);
        let v3 = eng.view_stat_epoch;

        eng.destroy_modifier(&bundle, mute_out.uid);
        assert!(eng.view_stat_epoch > v3);
        let v4 = eng.view_stat_epoch;

        eng.destroy_modifier(&bundle, spd_out.uid);
        assert!(eng.view_stat_epoch > v4);
        let v5 = eng.view_stat_epoch;

        eng.invalidate_stat_cache("");
        assert!(eng.view_stat_epoch > v5);
    }

    #[test]
    fn test_owner_id_interning_dense_slots_and_hot_events() {
        let mut eng = ModifierEngine::new();
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_Slot",
                r#"{"Modifiers":{
                    "M_Ev":{
                        "Properties":{"SpeedDelta":5},
                        "_CallbackList":[{"Event":"OnAfterAttack","CallbackConfig":[]}]
                    }
                }}"#,
            )
            .unwrap();
        assert_eq!(eng.get_owner_id("Unseen"), None);
        assert_eq!(eng.get_stat_sums("Unseen", StatType::Speed, false, None, false), (0.0, 0.0));
        assert!(!eng.has_event_listeners("OnAfterAttack", Some("Unseen")));

        let o1 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero1",
                    caster_id: "Hero1",
                    mod_name: "M_Ev",
                    ability_name: "Ab_Slot",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let o2 = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero2",
                    caster_id: "Hero2",
                    mod_name: "M_Ev",
                    ability_name: "Ab_Slot",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let s1 = eng.get_owner_id("Hero1").unwrap();
        let s2 = eng.get_owner_id("Hero2").unwrap();
        assert_ne!(s1, s2);
        assert_eq!(eng.get_modifier(o1.uid).unwrap().owner_slot, s1);
        assert_eq!(eng.get_modifier(o2.uid).unwrap().owner_slot, s2);
        assert!(eng.has_event_listeners("OnAfterAttack", Some("Hero1")));
        assert!(eng.has_event_listeners("OnAfterAttack", Some("Hero2")));

        let snap = eng.get_modifier(o1.uid).unwrap().clone();
        eng.destroy_modifier(&bundle, o1.uid);
        assert!(!eng.has_event_listeners("OnAfterAttack", Some("Hero1")));
        assert!(eng.has_event_listeners("OnAfterAttack", Some("Hero2")));

        // Restoring keeps dense slot stable and re-registers hot owner event
        eng.restore_modifier_instance(&bundle, snap);
        assert_eq!(eng.get_owner_id("Hero1"), Some(s1));
        assert_eq!(eng.get_modifier(o1.uid).unwrap().owner_slot, s1);
        assert!(eng.has_event_listeners("OnAfterAttack", Some("Hero1")));

        let taken = eng.take_owner_modifier_uids("Hero2");
        assert_eq!(taken, vec![o2.uid]);
        assert!(eng.owner_modifier_uids_slice("Hero2", None).is_empty());
    }

    #[test]
    fn test_modifier_map_sparse_set_lifecycle() {
        let mut eng = ModifierEngine::default();
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json("Ab_Map", r#"{"Modifiers":{"M_A":{}}}"#)
            .unwrap();
        let out = eng
            .add_modifier(
                &bundle,
                AddModifierParams {
                    owner_id: "Hero",
                    caster_id: "Hero",
                    mod_name: "M_A",
                    ability_name: "Ab_Map",
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap();
        let base = eng.get_modifier(out.uid).unwrap().clone();

        let mut map = ModifierMap::default();
        assert!(map.is_empty());
        assert!(map.get(&1).is_none());

        let mk = |uid: u64, name: &str| {
            let mut m = base.clone();
            m.uid = uid;
            m.name = name.to_string();
            m
        };

        assert!(map.insert(1, mk(1, "A")).is_none());
        assert!(map.insert(5, mk(5, "B")).is_none());
        assert!(map.insert(3, mk(3, "C")).is_none());
        assert_eq!(map.len(), 3);
        assert_eq!(map.get(&1).unwrap().name, "A");
        assert_eq!(map.get(&5).unwrap().name, "B");
        assert_eq!(map.get(&3).unwrap().name, "C");

        // Overwrite existing slot
        let prev = map.insert(5, mk(5, "B2")).unwrap();
        assert_eq!(prev.name, "B");
        assert_eq!(map.len(), 3);
        assert_eq!(map.get(&5).unwrap().name, "B2");

        // Mutate in place
        map.get_mut(&1).unwrap().name = "A2".to_string();
        assert_eq!(map.get(&1).unwrap().name, "A2");

        // Remove middle (triggers swap_remove with last element uid=3)
        let rem = map.remove(&5).unwrap();
        assert_eq!(rem.name, "B2");
        assert!(map.remove(&5).is_none());
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(&3).unwrap().name, "C");
        assert_eq!(map.get(&1).unwrap().name, "A2");

        // Remove first, verify remaining
        assert_eq!(map.remove(&1).unwrap().name, "A2");
        assert_eq!(map.len(), 1);
        assert_eq!(map.get(&3).unwrap().name, "C");

        // Re-insert into previously removed uid
        assert!(map.insert(5, mk(5, "B3")).is_none());
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(&5).unwrap().name, "B3");

        map.clear();
        assert!(map.is_empty());
        assert!(map.get(&3).is_none());
    }
}
