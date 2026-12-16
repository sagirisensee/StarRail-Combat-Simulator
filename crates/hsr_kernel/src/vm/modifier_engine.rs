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
    /// Battle action value at which the current duration was applied/refreshed.
    pub applied_av: f64,
    /// Whether this application/refresh happened inside an OnListenBpChange callback.
    pub applied_by_bp_listener: bool,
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
    pub range_states: FxHashMap<(String, usize, usize), bool>,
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
    pub current_av: f64,
    pub applied_by_bp_listener: bool,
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

type StatCacheKey = (bool, Option<StatusCategory>, bool);

#[derive(Debug, Default, Clone)]
pub struct ModifierEngine {
    next_uid: u64,
    next_order: u64,
    pub by_uid: FxHashMap<u64, VmModifierInstance>,
    pub by_owner: FxHashMap<String, Vec<u64>>,
    by_owner_name: FxHashMap<String, FxHashMap<String, Vec<u64>>>,
    by_event: FxHashMap<String, FxHashSet<u64>>,
    by_event_owner: FxHashMap<String, FxHashMap<String, FxHashSet<u64>>>,
    stat_cache_by_owner: FxHashMap<String, FxHashMap<StatCacheKey, FxHashMap<StatType, (f64, f64)>>>,
    pub stat_epoch: u64,
    reinit_zero_props_by_owner: FxHashMap<String, FxHashSet<String>>,
    deferred_prev_props_by_uid: FxHashMap<u64, FxHashMap<String, f64>>,
    pub(crate) skip_turn_end_uids: FxHashSet<u64>,
    turn_end_ticked_turn_key: Option<(String, i64)>,
    pub one_more_per_turn_owners: FxHashSet<String>,
    pub active_hit_order_cutoff: Option<u64>,
    apc_watcher_uids: Vec<u64>,
    dvc_watcher_uids: Vec<u64>,
    epc_watcher_uids: Vec<u64>,
}

impl ModifierEngine {
    pub fn new() -> Self {
        Self {
            next_uid: 1,
            next_order: 1,
            ..Default::default()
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

    pub fn invalidate_stat_cache(&mut self, owner_id: &str) {
        self.stat_cache_by_owner.remove(owner_id);
        self.stat_epoch = self.stat_epoch.wrapping_add(1);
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
        self.by_uid.get_mut(&uid).filter(|m| !m.destroyed)
    }

    pub fn get_owner_modifier_uids(&self, owner_id: &str, name: Option<&str>) -> Vec<u64> {
        let src = match name {
            Some(n) => self.by_owner_name.get(owner_id).and_then(|m| m.get(n)),
            None => self.by_owner.get(owner_id),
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

    pub fn has_behavior_flag(
        &self,
        owner_id: &str,
        flag: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> bool {
        let Some(uids) = self.by_owner.get(owner_id) else {
            return false;
        };
        for &uid in uids {
            if let Some(m) = self.by_uid.get(&uid) {
                if m.destroyed {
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
        if let Some(uids) = self.by_owner.get(entity_id) {
            for &uid in uids {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed {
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

    pub fn get_element_res_pen(&self, entity_id: &str, element: &str) -> f64 {
        if entity_id.is_empty() || entity_id == "__LEVEL__" || entity_id == "__LIGHT_TEAM__" {
            return 0.0;
        }
        let Some(prop) = element_penetrate_prop(element) else {
            return 0.0;
        };
        let mut total = 0.0;
        if let Some(uids) = self.by_owner.get(entity_id) {
            for &uid in uids {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed {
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
        if let Some(uids) = self.by_owner.get(entity_id) {
            for &uid in uids {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed {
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
        if let Some(uids) = self.by_owner.get(entity_id) {
            for &uid in uids {
                if let Some(m) = self.by_uid.get(&uid) {
                    if !m.destroyed {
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

        let def_opt = bundle
            .lookup_modifier(eff_mod_name, params.ability_name)
            .or_else(|| {
                if !params.reference_mod_name.is_empty()
                    && params.reference_mod_name != eff_mod_name
                {
                    bundle.lookup_modifier(params.reference_mod_name, params.ability_name)
                } else {
                    None
                }
            });
        let default_def = ModifierDef::default();
        let def = def_opt.unwrap_or(&default_def);

        // DependencyOnAdd check
        if let Some(dep_name) = &def.dependency_on_add {
            if !self.has_modifier(params.owner_id, dep_name, None) {
                return None;
            }
        }

        // Official Endurance / EnduranceLogicOnly CC immunity
        let is_ctrl = def.behavior_flags.contains("STAT_CTRL")
            || def.behavior_flags.contains("DisableAction")
            || eff_mod_name == "MCommon_Entangle";
        if is_ctrl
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

        // Resolve Stacking collisions
        let existing_uids = self.get_owner_modifier_uids(params.owner_id, Some(eff_mod_name));
        let mut target_existing_uid: Option<u64> = None;
        let mut replaced_existing = false;

        match stacking {
            StackingType::ReplaceByCaster | StackingType::Stack => {
                for uid in &existing_uids {
                    if self
                        .by_uid
                        .get(uid)
                        .is_some_and(|m| m.caster_id == params.caster_id)
                    {
                        target_existing_uid = Some(*uid);
                        break;
                    }
                }
            }
            StackingType::Unique | StackingType::EntityUnique => {
                if let Some(&first_uid) = existing_uids.first() {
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
                let refreshed = self.get_owner_modifier_uids(params.owner_id, Some(eff_mod_name));
                target_existing_uid = refreshed.first().copied();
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
                let refreshed = self.get_owner_modifier_uids(params.owner_id, Some(eff_mod_name));
                if let Some(&first_uid) = refreshed.first() {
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
                target_existing_uid = existing_uids.first().copied();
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
            mod_inst.applied_av = params.current_av;
            mod_inst.applied_by_bp_listener = params.applied_by_bp_listener;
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
            if mod_inst.behavior_flags.is_empty() && !def.behavior_flags.is_empty() {
                mod_inst.behavior_flags = def.behavior_flags.clone();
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
            let inst = VmModifierInstance {
                uid: new_uid,
                spawn_order: order,
                applied_av: params.current_av,
                applied_by_bp_listener: params.applied_by_bp_listener,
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
            self.by_owner
                .entry(params.owner_id.to_string())
                .or_default()
                .push(new_uid);
            self.by_owner_name
                .entry(params.owner_id.to_string())
                .or_default()
                .entry(eff_mod_name.to_string())
                .or_default()
                .push(new_uid);
            for ev_name in def.callbacks_by_event.keys() {
                self.by_event
                    .entry(ev_name.clone())
                    .or_default()
                    .insert(new_uid);
                self.by_event_owner
                    .entry(ev_name.clone())
                    .or_default()
                    .entry(params.owner_id.to_string())
                    .or_default()
                    .insert(new_uid);
            }
            if !def.on_property_change.is_empty() {
                self.apc_watcher_uids.push(new_uid);
            }
            if !def.on_dynamic_value_change.is_empty() {
                self.dvc_watcher_uids.push(new_uid);
            }
            if !def.on_elation_point_change.is_empty() {
                self.epc_watcher_uids.push(new_uid);
            }
            self.stat_epoch = self.stat_epoch.wrapping_add(1);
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
            let mut static_vals = Vec::with_capacity(def.static_properties.len());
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
                        static_vals.push((prop_name.clone(), val));
                    }
                }
            }
            if !static_vals.is_empty() {
                if let Some(m) = self.by_uid.get_mut(&uid) {
                    if !is_new {
                        m.properties.clear();
                        m.convert_properties.clear();
                    }
                    for (pn, val) in static_vals {
                        *m.properties.entry(pn).or_insert(0.0) += val;
                    }
                }
                self.invalidate_stat_cache(params.owner_id);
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
                    && self.turn_end_ticked_turn_key
                        != Some((params.owner_id.to_string(), params.current_turn_id))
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
        let owner_id = if let Some(m) = self.by_uid.get_mut(&uid) {
            m.properties = props;
            m.convert_properties = conv;
            Some(m.owner_id.clone())
        } else {
            None
        };
        if let Some(oid) = owner_id {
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
        let (owner_id, mod_name, ref_name, ability_name, had_props) = {
            let Some(m) = self.by_uid.get_mut(&uid) else {
                return;
            };
            if m.destroyed {
                return;
            }
            let hp = !m.properties.is_empty() || !m.convert_properties.is_empty();
            m.properties.clear();
            m.convert_properties.clear();
            (
                m.owner_id.clone(),
                m.name.clone(),
                m.reference_mod_name.clone(),
                m.ability_name.clone(),
                hp,
            )
        };
        let mut wrote_static = false;
        if let Some(def) = bundle.lookup_modifier_with_ref(&mod_name, &ref_name, &ability_name) {
            if !def.static_properties.is_empty() {
                let mut static_vals = Vec::with_capacity(def.static_properties.len());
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
                            static_vals.push((prop_name.clone(), val));
                        }
                    }
                }
                if !static_vals.is_empty() {
                    if let Some(m) = self.by_uid.get_mut(&uid) {
                        for (pn, val) in static_vals {
                            *m.properties.entry(pn).or_insert(0.0) += val;
                        }
                        wrote_static = true;
                    }
                }
            }
        }
        if had_props || wrote_static {
            self.invalidate_stat_cache(&owner_id);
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
        let owner_id = {
            let Some(m) = self.by_uid.get_mut(&uid) else {
                return;
            };
            if m.destroyed {
                return;
            }
            if let Some(base_prop) = convert_property_pair(prop_name) {
                if is_refresh {
                    m.convert_properties.insert(base_prop.to_string(), value);
                    m.properties.insert(prop_name.to_string(), value);
                } else {
                    *m.convert_properties
                        .entry(base_prop.to_string())
                        .or_insert(0.0) += value;
                    *m.properties.entry(prop_name.to_string()).or_insert(0.0) += value;
                }
            } else if is_convert {
                if is_refresh {
                    m.convert_properties.insert(prop_name.to_string(), value);
                    m.properties.insert(prop_name.to_string(), value);
                } else {
                    *m.convert_properties
                        .entry(prop_name.to_string())
                        .or_insert(0.0) += value;
                    *m.properties.entry(prop_name.to_string()).or_insert(0.0) += value;
                }
            } else if is_refresh {
                m.properties.insert(prop_name.to_string(), value);
            } else {
                *m.properties.entry(prop_name.to_string()).or_insert(0.0) += value;
            }
            m.owner_id.clone()
        };
        self.invalidate_stat_cache(&owner_id);
    }

    pub fn sum_convert_property(
        &self,
        entity_id: &str,
        convert_prop_name: &str,
        base_prop_name: &str,
    ) -> f64 {
        let mut total = 0.0;
        if let Some(uids) = self.by_owner.get(entity_id) {
            for &uid in uids {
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
        let cache_key: StatCacheKey = (exclude_transfers, category, is_enemy);
        if let Some(owner_cache) = self.stat_cache_by_owner.get(entity_name) {
            if let Some(table) = owner_cache.get(&cache_key) {
                return table
                    .get(&canonical_stat_bucket(stat_type))
                    .copied()
                    .unwrap_or((0.0, 0.0));
            }
        }
        let table = self.compute_stat_table(entity_name, exclude_transfers, category, is_enemy);
        let res = table
            .get(&canonical_stat_bucket(stat_type))
            .copied()
            .unwrap_or((0.0, 0.0));
        self.stat_cache_by_owner
            .entry(entity_name.to_string())
            .or_default()
            .insert(cache_key, table);
        res
    }

    pub fn get_stat_sums_ref(
        &self,
        entity_name: &str,
        stat_type: StatType,
        exclude_transfers: bool,
        category: Option<StatusCategory>,
        is_enemy: bool,
    ) -> (f64, f64) {
        let cache_key: StatCacheKey = (exclude_transfers, category, is_enemy);
        if let Some(owner_cache) = self.stat_cache_by_owner.get(entity_name) {
            if let Some(table) = owner_cache.get(&cache_key) {
                return table
                    .get(&canonical_stat_bucket(stat_type))
                    .copied()
                    .unwrap_or((0.0, 0.0));
            }
        }
        let table = self.compute_stat_table(entity_name, exclude_transfers, category, is_enemy);
        table
            .get(&canonical_stat_bucket(stat_type))
            .copied()
            .unwrap_or((0.0, 0.0))
    }

    fn compute_stat_table(
        &self,
        entity_name: &str,
        exclude_transfers: bool,
        category: Option<StatusCategory>,
        is_enemy: bool,
    ) -> FxHashMap<StatType, (f64, f64)> {
        let mut table: FxHashMap<StatType, (f64, f64)> = FxHashMap::default();
        let zero_props = self.reinit_zero_props_by_owner.get(entity_name);
        if let Some(uids) = self.by_owner.get(entity_name) {
            for &uid in uids {
                let Some(m) = self.by_uid.get(&uid) else {
                    continue;
                };
                if m.stats_detached || m.destroyed {
                    continue;
                }
                let props = self
                    .deferred_prev_props_by_uid
                    .get(&uid)
                    .unwrap_or(&m.properties);
                if props.is_empty() {
                    continue;
                }

                let mut mapped: Vec<(StatType, ModifierOp, f64)> = Vec::new();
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
                    if is_enemy && prop_name == "DefenceAddedRatio" {
                        if category == Some(StatusCategory::Buff) {
                            continue;
                        }
                        if fval < 0.0 {
                            has_def_debuff = true;
                        }
                        mapped.push((StatType::DefShred, ModifierOp::Add, -fval));
                        continue;
                    }
                    let Some((st, op, is_conv)) = property_to_stat(prop_name) else {
                        continue;
                    };
                    if is_conv {
                        has_convert = true;
                    }
                    if st == StatType::Vulnerability && fval > 0.0 {
                        has_vuln = true;
                    }
                    mapped.push((st, op, fval));
                }

                if mapped.is_empty() {
                    continue;
                }
                if has_convert && exclude_transfers {
                    continue;
                }
                if let Some(req_cat) = category {
                    let mod_cat = if m.status_type == "Debuff"
                        || m.behavior_flags.contains("STAT_DEBUFF")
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

                for (mod_stat, mod_op, mod_val) in mapped {
                    let bucket = canonical_stat_bucket(mod_stat);
                    let entry = table.entry(bucket).or_insert((0.0, 0.0));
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
            }
        }

        table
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
        let (owner_id, mod_name, ref_name, ability_name, sub_links, had_props) = {
            let Some(m) = self.by_uid.get_mut(&uid) else {
                return;
            };
            if m.destroyed {
                return;
            }
            m.destroyed = true;
            m.stats_detached = true;
            (
                m.owner_id.clone(),
                m.name.clone(),
                m.reference_mod_name.clone(),
                m.ability_name.clone(),
                m.sub_modifier_links.clone(),
                !m.properties.is_empty(),
            )
        };
        destroyed_uids.push(uid);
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
        self.by_uid.remove(&uid);

        if let Some(def) = bundle.lookup_modifier_with_ref(&mod_name, &ref_name, &ability_name) {
            for ev_name in def.callbacks_by_event.keys() {
                if let Some(b) = self.by_event.get_mut(ev_name) {
                    b.remove(&uid);
                }
                if let Some(by_own) = self.by_event_owner.get_mut(ev_name) {
                    if let Some(ob) = by_own.get_mut(&owner_id) {
                        ob.remove(&uid);
                        if ob.is_empty() {
                            by_own.remove(&owner_id);
                        }
                    }
                }
            }
        }
        if let Some(list) = self.by_owner.get_mut(&owner_id) {
            list.retain(|&u| u != uid);
        }
        if let Some(by_name) = self.by_owner_name.get_mut(&owner_id) {
            if let Some(list) = by_name.get_mut(&mod_name) {
                list.retain(|&u| u != uid);
                if list.is_empty() {
                    by_name.remove(&mod_name);
                }
            }
        }
        if !self.apc_watcher_uids.is_empty() {
            self.apc_watcher_uids.retain(|&u| u != uid);
        }
        if !self.dvc_watcher_uids.is_empty() {
            self.dvc_watcher_uids.retain(|&u| u != uid);
        }
        if !self.epc_watcher_uids.is_empty() {
            self.epc_watcher_uids.retain(|&u| u != uid);
        }
        if had_props || had_def {
            self.invalidate_stat_cache(&owner_id);
        }

        // Cascade DependencyOnRemove if no other instance of mod_name remains on owner
        if !self.has_modifier(&owner_id, &mod_name, None) {
            let dep_uids: Vec<u64> = self
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .filter(|&u| {
                    self.by_uid.get(&u).is_some_and(|dm| {
                        !dm.destroyed
                            && dm.dependency_on_remove.as_deref() == Some(mod_name.as_str())
                    })
                })
                .collect();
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
            self.turn_end_ticked_turn_key = Some((actor_id.to_string(), current_turn_id));
        }
        let all_uids: Vec<u64> = self.by_uid.keys().copied().collect();
        let mut expired = Vec::new();
        for uid in all_uids {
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
        let Some(all_uids) = self.by_event.get(event_name) else {
            return false;
        };
        if all_uids.is_empty() {
            return false;
        }
        let is_listen = event_name.starts_with("OnListen");
        if let (Some(oid), false) = (owner_id, is_listen) {
            self.by_event_owner
                .get(event_name)
                .and_then(|m| m.get(oid))
                .is_some_and(|s| !s.is_empty())
        } else {
            true
        }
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
        let is_listen = event_name.starts_with("OnListen");
        let is_owner_scoped = owner_id.is_some() && !is_listen;
        let bucket = if is_owner_scoped {
            self.by_event_owner
                .get(event_name)
                .and_then(|m| m.get(owner_id.unwrap()))
        } else {
            self.by_event.get(event_name)
        };
        let Some(uids) = bucket else {
            return Vec::new();
        };

        struct SortEntry {
            extra_bucket: i32,
            priority: i32,
            hostile_caster: u8,
            ent_pos: i64,
            maze_order: i32,
            spawn_order: u64,
            cb_idx: usize,
            item: DispatchedCallbackRef,
        }

        let mut entries: Vec<SortEntry> = Vec::new();
        for &uid in uids {
            let Some(m) = self.by_uid.get(&uid) else {
                continue;
            };
            if m.destroyed || m.stats_detached || Some(uid) == exclude_modifier_uid {
                continue;
            }
            if event_name == "OnListenCharacterCreate"
                && param_entity_id.is_some_and(|pe| m.owner_id == pe)
            {
                continue;
            }
            if event_name == "OnBeforeHitAll" {
                if let Some(cutoff) = self.active_hit_order_cutoff {
                    if m.spawn_order >= cutoff {
                        continue;
                    }
                }
            }
            if event_name == "OnTriggerBreak" && m.name == "TriggerStanceCountDown_Test" {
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
            let Some(def) = bundle.lookup_modifier_with_ref(&m.name, &m.reference_mod_name, &m.ability_name) else {
                continue;
            };
            let Some(cbs) = def.callbacks_by_event.get(event_name) else {
                continue;
            };
            for cb in cbs {
                if already_done.is_some_and(|ad| ad.contains(&(uid, cb.cb_idx))) {
                    continue;
                }
                let extra_bucket = if event_name == "OnAfterAttack"
                    && m.ability_name.starts_with("Ability2")
                    && !cb.has_attack_damage
                {
                    1
                } else {
                    0
                };
                let (ent_pos, maze_order) = if event_name == "OnEnterBattle" {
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
                let hostile_caster = if event_name == "OnAfterAttack" {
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
                entries.push(SortEntry {
                    extra_bucket,
                    priority: cb.priority,
                    hostile_caster,
                    ent_pos,
                    maze_order,
                    spawn_order: m.spawn_order,
                    cb_idx: cb.cb_idx,
                    item: DispatchedCallbackRef {
                        priority: cb.priority,
                        spawn_order: m.spawn_order,
                        cb_idx: cb.cb_idx,
                        mod_uid: uid,
                        mod_name: m.name.clone(),
                        owner_id: m.owner_id.clone(),
                        ability_name: m.ability_name.clone(),
                    },
                });
            }
        }

        if entries.len() > 1 {
            if event_name == "OnAfterAttack" {
                entries.sort_by_key(|e| (e.extra_bucket, e.priority, e.hostile_caster, e.spawn_order, e.cb_idx));
            } else if event_name == "OnEnterBattle" {
                entries.sort_by_key(|e| (e.priority, e.ent_pos, e.maze_order, e.spawn_order, e.cb_idx));
            } else {
                entries.sort_by_key(|e| (e.priority, e.spawn_order, e.cb_idx));
            }
        }

        entries.into_iter().map(|e| e.item).collect()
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

        if let Some(def) = bundle.lookup_modifier_with_ref(&inst.name, &inst.reference_mod_name, &inst.ability_name) {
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
                self.by_event
                    .entry(ev_name.clone())
                    .or_default()
                    .insert(uid);
                self.by_event_owner
                    .entry(ev_name.clone())
                    .or_default()
                    .entry(inst.owner_id.clone())
                    .or_default()
                    .insert(uid);
            }
            if !def.on_property_change.is_empty() {
                self.apc_watcher_uids.push(uid);
            }
            if !def.on_dynamic_value_change.is_empty() {
                self.dvc_watcher_uids.push(uid);
            }
            if !def.on_elation_point_change.is_empty() {
                self.epc_watcher_uids.push(uid);
            }
        }

        let owner_id = inst.owner_id.clone();
        let mod_name = inst.name.clone();
        if mod_name == "OneMorePerTurn" && !owner_id.is_empty() {
            self.one_more_per_turn_owners.insert(owner_id.clone());
        }
        self.by_uid.insert(uid, inst);
        self.by_owner.entry(owner_id.clone()).or_default().push(uid);
        self.by_owner_name
            .entry(owner_id.clone())
            .or_default()
            .entry(mod_name)
            .or_default()
            .push(uid);
        self.invalidate_stat_cache(&owner_id);
        uid
    }

    pub fn active_count(&self, owner_id: Option<&str>) -> usize {
        match owner_id {
            Some(oid) => self.get_owner_modifier_uids(oid, None).len(),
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

    #[inline]
    pub fn has_apc_watchers(&self) -> bool {
        !self.apc_watcher_uids.is_empty()
    }

    #[inline]
    pub fn has_dvc_watchers(&self) -> bool {
        !self.dvc_watcher_uids.is_empty()
    }

    #[inline]
    pub fn has_epc_watchers(&self) -> bool {
        !self.epc_watcher_uids.is_empty()
    }

    fn collect_sorted_watchers(&self, list: &[u64]) -> Vec<u64> {
        if list.is_empty() {
            return Vec::new();
        }
        if list.len() == 1 {
            let u = list[0];
            return if self.by_uid.get(&u).is_some_and(|m| !m.destroyed) {
                vec![u]
            } else {
                Vec::new()
            };
        }
        let mut pairs: Vec<(u64, u64)> = list
            .iter()
            .filter_map(|&u| {
                self.by_uid
                    .get(&u)
                    .filter(|m| !m.destroyed)
                    .map(|m| (m.spawn_order, u))
            })
            .collect();
        pairs.sort_unstable_by_key(|&(ord, uid)| (ord, uid));
        pairs.into_iter().map(|(_, uid)| uid).collect()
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
    }
}
