//! DoT / Detonation archetype solver profile.
//!
//! 100% data- and mechanics-driven (zero hardcoded character names): classifies actors
//! from [`TeamSignals`] and live `ConfigAbility` definitions inside [`TurnSimulator`].
//!
//! Core heuristics:
//! - Same-AV `order_ready_ults`: DoT appliers & zone/debuff ults → ATK/energy-battery supports
//!   → DoT detonators (apply-before-detonate).
//! - `priority_hold_rules`: `UntilBeforeEnemyTurn` for primary DoT detonators (detonate after
//!   all DoTs/zones land and before enemy turn ticks/resets stacks) and `UntilAfterActorTurn`
//!   waiting on the earliest upcoming DoT applier.
//! - `seed_bias` / `adaptive_sp_bias`: keep DoT detonators on `E` while biasing appliers and
//!   energy/sustain supports toward `EAA`/`EA` so high-upside SP-funnel rotations are explored
//!   in Seeds 1 & 2.
//! - `extra_lns_pairs` / `score_tie_break`: pair DoT appliers (and energy batteries) with DoT
//!   detonators in 2-Ult LNS; favor active DoT coverage and SP headroom on ties.

use crate::beam::HoldRule;
use crate::freerun::RolloutMetrics;
use crate::solver::archetype::{ArchetypeKind, ArchetypeProfile, TeamSignals};
use hsr_kernel::entity::Entity;
use hsr_kernel::simulator::TurnSimulator;
use hsr_kernel::vm::modifier_engine::VmModifierInstance;
use rustc_hash::FxHashSet;
use serde_json::Value;

pub struct DotProfile;

/// Mechanics-driven per-actor role inside a DoT team.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DotActorRole {
    /// Actor's Skill (`Skill02`) immediately detonates/triggers DoTs (highest SP priority).
    pub is_skill_detonator: bool,
    /// Actor's Ultimate (`Skill03`) immediately detonates/triggers DoTs.
    pub is_ult_detonator: bool,
    /// Actor's Ultimate deploys a Halo/Zone, DoT-enhancement, or vulnerability/DoT modifier.
    pub ult_applies_zone_or_debuff: bool,
    /// Actor applies DoT debuffs (via `TeamSignals` or scanned ability JSON).
    pub is_dot_applier: bool,
    /// Actor detonates DoTs (via `TeamSignals` or scanned Skill/Ult JSON).
    pub is_dot_detonator: bool,
    /// Actor's Ultimate refills/activates team energy.
    pub is_energy_support: bool,
    /// Harmony/Abundance/Preservation or team energy battery support (non-detonator).
    pub is_non_dot_support: bool,
}

impl DotActorRole {
    /// Same-AV Ult ordering tier (lower = cast earlier):
    /// 0 = DoT appliers & zone/debuff ults (including zone-deploying hybrid ults without Skill detonation)
    /// 1 = ATK / energy-battery / sustain supports
    /// 2 = Neutral / other non-detonator actors
    /// 3 = DoT detonators (Skill detonators or pure detonators)
    pub(crate) fn ult_order_tier(self) -> u8 {
        let is_zone_or_applier_first = (self.is_dot_applier || self.ult_applies_zone_or_debuff)
            && !self.is_skill_detonator
            && (!self.is_ult_detonator || self.ult_applies_zone_or_debuff);
        if is_zone_or_applier_first {
            0
        } else if !self.is_dot_detonator && (self.is_energy_support || self.is_non_dot_support) {
            1
        } else if !self.is_dot_detonator {
            2
        } else {
            3
        }
    }

    /// Secondary sort key within the same tier: non-detonating appliers before hybrid zone+detonate ults.
    pub(crate) fn ult_order_subtier(self) -> u8 {
        u8::from(self.is_ult_detonator || self.is_skill_detonator)
    }

    /// True when this actor is a primary DoT detonator whose Ult should be considered for
    /// `UntilBeforeEnemyTurn` (excludes zone-deploying ults that shouldn't be delayed across
    /// ally turns).
    pub(crate) fn wants_pre_enemy_detonate_hold(self) -> bool {
        self.is_skill_detonator || (self.is_dot_detonator && !self.ult_applies_zone_or_debuff)
    }
}

#[derive(Default)]
struct AbilityScanFlags {
    has_dot_detonate: bool,
    has_dot_apply: bool,
    has_zone_or_debuff: bool,
    has_team_energy_refill: bool,
}

fn json_field_str<'a>(v: &'a Value) -> Option<&'a str> {
    match v {
        Value::String(s) => Some(s.as_str()),
        Value::Object(m) => m
            .get("Value")
            .and_then(Value::as_str)
            .or_else(|| m.get("Alias").and_then(Value::as_str)),
        _ => None,
    }
}

fn is_dot_modifier_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.contains("dot")
        || low.contains("shock")
        || low.contains("bleed")
        || low.contains("burn")
        || low.contains("windsheer")
        || low.contains("arcana")
}

fn is_zone_or_debuff_modifier_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    is_dot_modifier_name(&low)
        || low.contains("halo")
        || low.contains("zone")
        || low.contains("enhance")
        || low.contains("takenratio")
        || low.contains("defdown")
        || low.contains("vuln")
}

fn scan_dot_value(
    sim: &TurnSimulator,
    v: &Value,
    flags: &mut AbilityScanFlags,
    pending_abilities: &mut Vec<String>,
    pending_templates: &mut Vec<String>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for item in arr {
                scan_dot_value(sim, item, flags, pending_abilities, pending_templates, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(t) = map.get("$type").and_then(Value::as_str) {
                match t {
                    "RPG.GameCore.TriggerAbility" => {
                        if let Some(aname) = map.get("AbilityName").and_then(json_field_str) {
                            pending_abilities.push(aname.to_string());
                        }
                    }
                    "RPG.GameCore.IncludeTaskListTemplate" => {
                        if let Some(tname) = map.get("Name").and_then(json_field_str) {
                            pending_templates.push(tname.to_string());
                        }
                    }
                    "RPG.GameCore.TriggerDot"
                    | "RPG.GameCore.TriggerAllDot"
                    | "RPG.GameCore.DamageByDot" => {
                        flags.has_dot_detonate = true;
                    }
                    "RPG.GameCore.TriggerModifierCustomEvent" => {
                        if let Some(dk) = map.get("DynamicKey").and_then(json_field_str) {
                            let dkl = dk.to_ascii_lowercase();
                            if dkl.contains("dot_trigger") || dkl.contains("triggerdot") {
                                flags.has_dot_detonate = true;
                            }
                        }
                    }
                    "RPG.GameCore.DamageByAttackProperty" => {
                        if let Some(ft) = map.get("FormulaType").and_then(json_field_str) {
                            if ft.to_ascii_lowercase().contains("dot") {
                                flags.has_dot_detonate = true;
                            }
                        }
                    }
                    "RPG.GameCore.ByContainBehaviorFlag" => {
                        if let Some(flag) = map.get("Flag").and_then(json_field_str) {
                            if flag.to_ascii_lowercase().starts_with("stat_dot") {
                                flags.has_dot_apply = true;
                            }
                        }
                    }
                    "RPG.GameCore.AddModifier" => {
                        if let Some(mname) = map.get("ModifierName").and_then(json_field_str) {
                            if is_dot_modifier_name(mname) {
                                flags.has_dot_apply = true;
                            }
                            if is_zone_or_debuff_modifier_name(mname) {
                                flags.has_zone_or_debuff = true;
                            }
                        }
                    }
                    "RPG.GameCore.ModifySPNew" | "RPG.GameCore.ModifySP" => {
                        if let Some(tt) = map.get("TargetType").and_then(json_field_str) {
                            let ttl = tt.to_ascii_lowercase();
                            if ttl.contains("allteam") || ttl.contains("otherteam") {
                                flags.has_team_energy_refill = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            for val in map.values() {
                scan_dot_value(sim, val, flags, pending_abilities, pending_templates, depth + 1);
            }
        }
        _ => {}
    }
}

fn scan_ability_inner(
    sim: &TurnSimulator,
    ability_name: &str,
    flags: &mut AbilityScanFlags,
    visited_abilities: &mut FxHashSet<String>,
    visited_templates: &mut FxHashSet<String>,
) {
    if ability_name.is_empty()
        || visited_abilities.len() >= 12
        || !visited_abilities.insert(ability_name.to_string())
    {
        return;
    }
    let Some(ab) = sim.world.bundle.abilities.get(ability_name) else {
        return;
    };
    let mut pending_abilities = Vec::new();
    let mut pending_templates = Vec::new();
    for t in ab.on_start.iter() {
        scan_dot_value(sim, t, flags, &mut pending_abilities, &mut pending_templates, 0);
    }
    for mdef in ab.modifiers.values() {
        for bf in &mdef.behavior_flags {
            let bl = bf.to_ascii_lowercase();
            if bl.starts_with("stat_dot")
                || bl == "dot"
                || bl.contains("shock")
                || bl.contains("bleed")
                || bl.contains("burn")
                || bl.contains("windsheer")
            {
                flags.has_dot_apply = true;
            }
        }
        for cbs in mdef.callbacks_by_event.values() {
            for cb in cbs {
                for t in cb.tasks.iter() {
                    scan_dot_value(
                        sim,
                        t,
                        flags,
                        &mut pending_abilities,
                        &mut pending_templates,
                        0,
                    );
                }
            }
        }
    }
    while let Some(tname) = pending_templates.pop() {
        if visited_templates.len() >= 12 || !visited_templates.insert(tname.clone()) {
            continue;
        }
        let tpl = ab
            .task_list_templates
            .get(&tname)
            .or_else(|| sim.world.bundle.global_templates.get(&tname));
        if let Some(tasks) = tpl {
            for t in tasks.iter() {
                scan_dot_value(
                    sim,
                    t,
                    flags,
                    &mut pending_abilities,
                    &mut pending_templates,
                    0,
                );
            }
        }
    }
    for next_ab in pending_abilities {
        scan_ability_inner(sim, &next_ab, flags, visited_abilities, visited_templates);
    }
}

fn scan_ability(sim: &TurnSimulator, ability_name: &str) -> AbilityScanFlags {
    let mut flags = AbilityScanFlags::default();
    let mut visited_abilities = FxHashSet::default();
    let mut visited_templates = FxHashSet::default();
    scan_ability_inner(
        sim,
        ability_name,
        &mut flags,
        &mut visited_abilities,
        &mut visited_templates,
    );
    flags
}

pub(crate) fn inspect_actor_role(
    sim: &TurnSimulator,
    actor: &str,
    signals: &TeamSignals,
) -> DotActorRole {
    let mut role = DotActorRole {
        is_dot_applier: signals.dot_appliers.contains(actor),
        is_dot_detonator: signals.dot_detonators.contains(actor),
        is_energy_support: signals.team_energy_activators.contains(actor),
        ..Default::default()
    };

    if let Some(ss) = sim.skill_sets.get(actor) {
        let sk_flags = scan_ability(sim, &ss.skill_ability);
        if sk_flags.has_dot_detonate {
            role.is_skill_detonator = true;
            role.is_dot_detonator = true;
        }
        if sk_flags.has_dot_apply {
            role.is_dot_applier = true;
        }
        let ult_flags = scan_ability(sim, &ss.ult_ability);
        if ult_flags.has_dot_detonate {
            role.is_ult_detonator = true;
            role.is_dot_detonator = true;
        }
        if ult_flags.has_dot_apply {
            role.is_dot_applier = true;
        }
        if ult_flags.has_zone_or_debuff {
            role.ult_applies_zone_or_debuff = true;
        }
        if ult_flags.has_team_energy_refill {
            role.is_energy_support = true;
        }
    }

    let path = signals
        .actor_paths
        .get(actor)
        .map(String::as_str)
        .unwrap_or("");
    if !role.is_dot_detonator
        && (role.is_energy_support
            || matches!(path, "harmony" | "abundance" | "preservation"))
    {
        role.is_non_dot_support = true;
    }
    role
}

fn is_living_enemy(e: &Entity) -> bool {
    e.is_enemy && !e.is_departed && (e.current_hp > 0.0 || e.is_infinite_hp)
}

fn is_dot_modifier_instance(m: &VmModifierInstance) -> bool {
    if m.destroyed {
        return false;
    }
    if m.behavior_flags.iter().any(|bf| {
        let bl = bf.to_ascii_lowercase();
        bl.starts_with("stat_dot")
            || bl == "dot"
            || bl.contains("shock")
            || bl.contains("bleed")
            || bl.contains("burn")
            || bl.contains("windsheer")
    }) {
        return true;
    }
    is_dot_modifier_name(&m.name)
}

/// Returns `true` when there is at least one living enemy and the next scheduled actor
/// (by lowest `distance_remaining`) is NOT already a living enemy (so `UntilBeforeEnemyTurn`
/// is not an immediate 0-turn no-op).
fn has_upcoming_enemy_turn_after_ally(sim: &TurnSimulator) -> bool {
    let mut has_enemy = false;
    let mut best_dist = f64::INFINITY;
    let mut best_is_enemy = false;

    for e in &sim.world.entities {
        if e.is_departed
            || e.is_stage_controller
            || e.is_battle_event
            || (e.current_hp <= 0.0 && !e.is_infinite_hp)
        {
            continue;
        }
        if e.is_enemy {
            has_enemy = true;
        }
        if e.distance_remaining < best_dist - 1e-6 {
            best_dist = e.distance_remaining;
            best_is_enemy = e.is_enemy;
        } else if (e.distance_remaining - best_dist).abs() <= 1e-6 && e.is_enemy {
            // Conservative: if an enemy is tied at the very front, treat it as already next.
            best_is_enemy = true;
        }
    }
    has_enemy && !best_is_enemy
}

fn enemy_has_active_dot_from(sim: &TurnSimulator, caster: &str) -> bool {
    for e in &sim.world.entities {
        if !is_living_enemy(e) {
            continue;
        }
        let uids = sim.world.modifier_engine.owner_modifier_uids_slice(&e.name, None);
        if !uids.is_empty() {
            for &uid in uids {
                if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                    if m.caster_id == caster && is_dot_modifier_instance(m) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn count_active_enemy_dot_score(sim: &TurnSimulator) -> f64 {
    let mut score = 0.0;
    for e in &sim.world.entities {
        if !is_living_enemy(e) {
            continue;
        }
        let uids = sim.world.modifier_engine.owner_modifier_uids_slice(&e.name, None);
        if !uids.is_empty() {
            for &uid in uids {
                if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                    if is_dot_modifier_instance(m) {
                        let extra_layers = (m.layer.max(1) - 1).min(20) as f64;
                        score += 1.0 + 0.05 * extra_layers;
                    }
                }
            }
        }
    }
    score
}

impl ArchetypeProfile for DotProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Dot
    }

    fn order_ready_ults(
        &self,
        sim: &TurnSimulator,
        ready: &mut Vec<String>,
        signals: &TeamSignals,
    ) {
        if ready.len() <= 1 {
            return;
        }
        // Strict apply-before-detonate same-AV ordering:
        // DoT appliers & zone/debuff ults → ATK/energy-battery supports → DoT detonators.
        // Rust's `sort_by_key` is stable, preserving prior order within identical tiers.
        ready.sort_by_key(|actor| {
            let role = inspect_actor_role(sim, actor, signals);
            (role.ult_order_tier(), role.ult_order_subtier())
        });
    }

    fn priority_hold_rules(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        upcoming: &[String],
        signals: &TeamSignals,
    ) -> Vec<(HoldRule, Option<String>)> {
        let role = inspect_actor_role(sim, actor, signals);
        if !role.is_dot_detonator {
            return Vec::new();
        }
        let mut out = Vec::new();

        // 1) Pre-enemy-turn detonation hold so detonations fire after all DoTs/zones are up
        //    and before enemy turns tick or reset stacks (skip zone-deploying ults and no-ops).
        if role.wants_pre_enemy_detonate_hold() && has_upcoming_enemy_turn_after_ally(sim) {
            out.push((
                HoldRule::UntilBeforeEnemyTurn {
                    remaining_player_turns: 5,
                },
                None,
            ));
        }

        // 2) Wait for the earliest upcoming DoT applier turn (skip `actor` itself and skip
        //    index 0 which `beam.rs` already emits unconditionally as a 1-turn applier anchor).
        for tgt in upcoming.iter().skip(1) {
            if tgt == actor {
                continue;
            }
            let tgt_role = inspect_actor_role(sim, tgt, signals);
            if (tgt_role.is_dot_applier || tgt_role.ult_applies_zone_or_debuff)
                && !tgt_role.is_skill_detonator
            {
                out.push((
                    HoldRule::UntilAfterActorTurn {
                        target_actor: tgt.clone(),
                        remaining_target_turns: 1,
                        remaining_player_turns: 5,
                    },
                    None,
                ));
                break;
            }
        }

        out
    }

    fn seed_bias(&self, policies: &[(String, String)], signals: &TeamSignals) -> i32 {
        if signals.dot_detonators.is_empty() && signals.dot_appliers.len() < 2 {
            return 0;
        }
        let mut score = 0i32;
        for (actor, policy) in policies {
            let is_detonator = signals.dot_detonators.contains(actor);
            let is_applier = signals.dot_appliers.contains(actor);
            let is_energy = signals.team_energy_activators.contains(actor);
            let path = signals
                .actor_paths
                .get(actor)
                .map(String::as_str)
                .unwrap_or("");
            let is_support = !is_detonator
                && (is_energy || matches!(path, "harmony" | "abundance" | "preservation"));

            if is_detonator {
                // Keep detonators on `E` every turn to maximize DoT triggers.
                score += match policy.as_str() {
                    "E" => 4,
                    "EA" => {
                        if is_applier {
                            1
                        } else {
                            0
                        }
                    }
                    "EAA" => -1,
                    "A" => -4,
                    _ => 0,
                };
            } else if is_support {
                // Bias energy-battery / sustain supports toward `EAA` / `EA` to funnel SP.
                score += match policy.as_str() {
                    "EAA" => 4,
                    "EA" => 2,
                    "A" => 1,
                    "E" => -3,
                    _ => 0,
                };
            } else if is_applier {
                // Bias pure DoT appliers toward `EA` / `EAA` so detonators never starve for SP.
                score += match policy.as_str() {
                    "EAA" | "EA" => 3,
                    "A" => 1,
                    "E" => -1,
                    _ => 0,
                };
            }
        }
        score
    }

    fn adaptive_sp_bias(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        signals: &TeamSignals,
    ) -> i32 {
        let role = inspect_actor_role(sim, actor, signals);
        let sp = sim.world.sp.current_sp;
        let max_sp = sim.world.sp.max_sp.max(3);

        if role.is_skill_detonator {
            if sp >= 1 {
                3
            } else {
                1
            }
        } else if role.is_dot_detonator {
            if sp >= 2 {
                2
            } else if sp == 1 {
                0
            } else {
                -1
            }
        } else if role.is_non_dot_support {
            if sp >= max_sp {
                0
            } else if sp <= 2 {
                -2
            } else {
                -1
            }
        } else if role.is_dot_applier {
            if sp >= (max_sp - 1).max(3) || !enemy_has_active_dot_from(sim, actor) {
                1
            } else if sp <= 1 {
                -2
            } else {
                -1
            }
        } else {
            0
        }
    }

    fn extra_lns_pairs(
        &self,
        sim: &TurnSimulator,
        signals: &TeamSignals,
    ) -> Vec<(String, String)> {
        let mut appliers: Vec<String> = Vec::new();
        let mut supports: Vec<String> = Vec::new();
        let mut detonators: Vec<String> = Vec::new();
        let mut skill_detonators: Vec<String> = Vec::new();

        for actor in &signals.team_actors {
            let role = inspect_actor_role(sim, actor, signals);
            if role.is_skill_detonator {
                skill_detonators.push(actor.clone());
            } else if role.is_dot_detonator {
                detonators.push(actor.clone());
                if role.ult_applies_zone_or_debuff {
                    appliers.push(actor.clone());
                }
            } else if role.is_dot_applier {
                appliers.push(actor.clone());
            } else if role.is_energy_support || role.is_non_dot_support {
                supports.push(actor.clone());
            }
        }
        // Prefer primary Skill detonators first in target list.
        let mut all_detonators = skill_detonators;
        all_detonators.extend(detonators);

        let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
        let mut pairs: Vec<(String, String)> = Vec::new();
        for first in appliers.iter().chain(supports.iter()) {
            for second in &all_detonators {
                if first == second {
                    continue;
                }
                let pair = (first.clone(), second.clone());
                if seen.insert(pair.clone()) {
                    pairs.push(pair);
                }
            }
        }
        pairs
    }

    fn score_tie_break(
        &self,
        sim: &TurnSimulator,
        _metrics: &RolloutMetrics,
        signals: &TeamSignals,
    ) -> f64 {
        let dot_score = count_active_enemy_dot_score(sim);
        let sp_headroom = 0.5 * (sim.world.sp.current_sp.max(0) as f64);
        let mut detonator_energy = 0.0;
        for actor in &signals.dot_detonators {
            if let Some(e) = sim.world.get_entity(actor) {
                if e.max_energy > 0.0 {
                    detonator_energy += 0.25 * (e.energy / e.max_energy).clamp(0.0, 1.0);
                }
            }
        }
        dot_score + sp_headroom + detonator_energy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsr_kernel::entity::Entity;
    use hsr_kernel::simulator::ActorSkillSet;
    use hsr_kernel::vm::ir::{AbilityDef, CallbackDef, ModifierDef};
    use hsr_kernel::vm::modifier_engine::AddModifierParams;
    use rustc_hash::FxHashMap;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn make_entity(
        id: u32,
        name: &str,
        is_enemy: bool,
        dist: f64,
        energy: f64,
        max_energy: f64,
    ) -> Entity {
        let mut e = Entity::new(hsr_kernel::entity::EntityId(id), name, 100.0, 1000.0, is_enemy);
        e.distance_remaining = dist;
        e.energy = energy;
        e.max_energy = max_energy;
        e
    }

    fn make_skill_set() -> ActorSkillSet {
        ActorSkillSet {
            basic_ability: String::new(),
            basic_sp_delta: 1,
            skill_ability: String::new(),
            skill_sp_delta: -1,
            ult_ability: String::new(),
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
            damaging_skill_keys: Default::default(),
        }
    }

    fn add_test_dot_modifier(
        sim: &mut TurnSimulator,
        owner: &str,
        caster: &str,
        mod_name: &str,
        layer: i32,
        flags: &[&str],
    ) {
        let mut mdef = ModifierDef::default();
        mdef.name = mod_name.to_string();
        for f in flags {
            mdef.behavior_flags.insert((*f).to_string());
        }
        let ab_name = format!("__test_ab_{mod_name}");
        let mut ab = AbilityDef {
            name: ab_name.clone(),
            ..Default::default()
        };
        ab.modifiers.insert(mod_name.to_string(), mdef);
        Arc::make_mut(&mut sim.world.bundle)
            .abilities
            .insert(ab_name.clone(), ab);
        let bundle = sim.world.bundle.clone();
        sim.world.modifier_engine.add_modifier(
            &bundle,
            AddModifierParams {
                owner_id: owner,
                caster_id: caster,
                mod_name,
                ability_name: &ab_name,
                reference_mod_name: mod_name,
                life_time: Some(2.0),
                count: Some(layer),
                max_layer: Some(50),
                halo_parent_uid: None,
                resolved_dynamics: FxHashMap::default(),
                custom_strings: FxHashMap::default(),
                is_layer_add: false,
                current_turn_entity: None,
                current_turn_id: 0,
            },
            |_| 0.0,
        );
    }

    fn make_dot_ability(name: &str, on_start: Vec<Value>) -> AbilityDef {
        AbilityDef {
            name: name.to_string(),
            on_start: Arc::from(on_start),
            modifiers: FxHashMap::default(),
            ..Default::default()
        }
    }

    fn make_sim_and_signals() -> (TurnSimulator, TeamSignals) {
        let mut sim = TurnSimulator::default();
        sim.world
            .entities
            .push(make_entity(1, "Detonator", false, 2000.0, 60.0, 120.0));
        sim.world
            .entities
            .push(make_entity(2, "HybridZone", false, 3000.0, 110.0, 110.0));
        sim.world
            .entities
            .push(make_entity(3, "Applier", false, 4000.0, 120.0, 120.0));
        sim.world
            .entities
            .push(make_entity(4, "Battery", false, 5000.0, 140.0, 140.0));
        sim.world
            .entities
            .push(make_entity(5, "Boss", true, 8000.0, 0.0, 0.0));
        sim.world.sp.current_sp = 3;
        sim.world.sp.max_sp = 5;

        // Register compiled Skill/Ult definitions using real HSR JSON shapes.
        let bundle = Arc::make_mut(&mut sim.world.bundle);
        bundle.abilities.insert(
            "Det_Skill".to_string(),
            make_dot_ability(
                "Det_Skill",
                vec![json!({
                    "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                    "DynamicKey": "DOT_TriggerRatio"
                })],
            ),
        );
        bundle.abilities.insert(
            "Det_Ult".to_string(),
            make_dot_ability(
                "Det_Ult",
                vec![
                    json!({
                        "$type": "RPG.GameCore.AddModifier",
                        "ModifierName": { "Value": "MCommon_DOT_Electric" }
                    }),
                    json!({
                        "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                        "DynamicKey": "DOT_TriggerRatio"
                    }),
                ],
            ),
        );
        bundle.abilities.insert(
            "Hyb_Ult".to_string(),
            make_dot_ability(
                "Hyb_Ult",
                vec![
                    json!({
                        "$type": "RPG.GameCore.AddModifier",
                        "ModifierName": { "Value": "MAvatar_Test_Skill03_HaloStatus" }
                    }),
                    json!({
                        "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                        "DynamicKey": "DOT_TriggerRatio"
                    }),
                ],
            ),
        );
        bundle.abilities.insert(
            "App_Ult".to_string(),
            make_dot_ability(
                "App_Ult",
                vec![json!({
                    "$type": "RPG.GameCore.AddModifier",
                    "ModifierName": { "Value": "MAvatar_Test_DOT_Enhance" }
                })],
            ),
        );
        bundle.abilities.insert(
            "Bat_Ult".to_string(),
            make_dot_ability(
                "Bat_Ult",
                vec![json!({
                    "$type": "RPG.GameCore.ModifySPNew",
                    "TargetType": {
                        "$type": "RPG.GameCore.TargetAlias",
                        "Alias": "AllTeammateOnlyAddSPOnceForServant"
                    }
                })],
            ),
        );

        let mut det_ss = make_skill_set();
        det_ss.skill_ability = "Det_Skill".to_string();
        det_ss.ult_ability = "Det_Ult".to_string();
        sim.skill_sets.insert("Detonator".to_string(), det_ss);

        let mut hyb_ss = make_skill_set();
        hyb_ss.ult_ability = "Hyb_Ult".to_string();
        sim.skill_sets.insert("HybridZone".to_string(), hyb_ss);

        let mut app_ss = make_skill_set();
        app_ss.ult_ability = "App_Ult".to_string();
        sim.skill_sets.insert("Applier".to_string(), app_ss);

        let mut bat_ss = make_skill_set();
        bat_ss.ult_ability = "Bat_Ult".to_string();
        sim.skill_sets.insert("Battery".to_string(), bat_ss);

        let mut signals = TeamSignals::default();
        signals.team_actors = vec![
            "Battery".to_string(),
            "Detonator".to_string(),
            "HybridZone".to_string(),
            "Applier".to_string(),
        ];
        signals
            .actor_paths
            .insert("Battery".to_string(), "abundance".to_string());
        signals
            .actor_paths
            .insert("Detonator".to_string(), "nihility".to_string());
        signals
            .actor_paths
            .insert("HybridZone".to_string(), "nihility".to_string());
        signals
            .actor_paths
            .insert("Applier".to_string(), "nihility".to_string());
        signals.dot_detonators.insert("Detonator".to_string());
        signals.dot_detonators.insert("HybridZone".to_string());
        signals.dot_appliers.insert("Detonator".to_string());
        signals.dot_appliers.insert("HybridZone".to_string());
        signals.dot_appliers.insert("Applier".to_string());
        signals.team_energy_activators.insert("Battery".to_string());

        (sim, signals)
    }

    fn dummy_metrics() -> RolloutMetrics {
        RolloutMetrics {
            policies: vec![],
            victory: true,
            defeat: false,
            final_av: 180.0,
            final_cycle: 1,
            final_wave: 1,
            wave_clear_avs: vec![],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 12,
            total_actions: 20,
            ult_count: 8,
            player_damage: 10_000_000.0,
            player_hits: 40,
            total_damage: 10_000_000.0,
            dpav100: 5_555_555.0,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        }
    }

    #[test]
    fn test_order_ready_ults_apply_before_support_before_detonate() {
        let (sim, signals) = make_sim_and_signals();
        let profile = DotProfile;

        let mut ready = vec![
            "Detonator".to_string(),
            "Battery".to_string(),
            "HybridZone".to_string(),
            "Applier".to_string(),
        ];
        profile.order_ready_ults(&sim, &mut ready, &signals);
        assert_eq!(
            ready,
            vec![
                "Applier".to_string(),
                "HybridZone".to_string(),
                "Battery".to_string(),
                "Detonator".to_string(),
            ]
        );
    }

    #[test]
    fn test_order_ready_ults_signals_only_fallback() {
        let sim = TurnSimulator::default();
        let mut signals = TeamSignals::default();
        signals.dot_detonators.insert("Det".to_string());
        signals.dot_appliers.insert("App".to_string());
        signals.team_energy_activators.insert("Bat".to_string());

        let mut ready = vec!["Det".to_string(), "Bat".to_string(), "App".to_string()];
        DotProfile.order_ready_ults(&sim, &mut ready, &signals);
        assert_eq!(ready, vec!["App", "Bat", "Det"]);
    }

    #[test]
    fn test_priority_hold_rules_pre_enemy_and_applier_wait() {
        let (mut sim, signals) = make_sim_and_signals();
        let profile = DotProfile;
        let upcoming = vec!["Battery".to_string(), "Applier".to_string()];

        // Skill detonator gets UntilBeforeEnemyTurn + UntilAfterActorTurn(Applier).
        let rules = profile.priority_hold_rules(&sim, "Detonator", &upcoming, &signals);
        assert_eq!(
            rules,
            vec![
                (
                    HoldRule::UntilBeforeEnemyTurn {
                        remaining_player_turns: 5
                    },
                    None
                ),
                (
                    HoldRule::UntilAfterActorTurn {
                        target_actor: "Applier".to_string(),
                        remaining_target_turns: 1,
                        remaining_player_turns: 5,
                    },
                    None
                ),
            ]
        );

        // Hybrid zone+detonate ult does NOT emit UntilBeforeEnemyTurn (avoid delaying zone),
        // but still waits on an upcoming pure applier at idx >= 1.
        let hyb_rules = profile.priority_hold_rules(&sim, "HybridZone", &upcoming, &signals);
        assert_eq!(
            hyb_rules,
            vec![(
                HoldRule::UntilAfterActorTurn {
                    target_actor: "Applier".to_string(),
                    remaining_target_turns: 1,
                    remaining_player_turns: 5,
                },
                None
            )]
        );

        // Pure applier and energy battery emit no extra hold rules.
        assert!(profile
            .priority_hold_rules(&sim, "Applier", &upcoming, &signals)
            .is_empty());
        assert!(profile
            .priority_hold_rules(&sim, "Battery", &upcoming, &signals)
            .is_empty());

        // If the enemy is already the very next actor on the timeline, skip UntilBeforeEnemyTurn.
        sim.world.get_entity_mut("Boss").unwrap().distance_remaining = 500.0;
        let rules_enemy_next =
            profile.priority_hold_rules(&sim, "Detonator", &upcoming, &signals);
        assert!(!rules_enemy_next
            .iter()
            .any(|(r, _)| matches!(r, HoldRule::UntilBeforeEnemyTurn { .. })));
    }

    #[test]
    fn test_seed_bias_prefers_detonator_e_and_support_eaa() {
        let (_sim, signals) = make_sim_and_signals();
        let profile = DotProfile;

        let sp_funnel = vec![
            ("Battery".to_string(), "EAA".to_string()),
            ("Detonator".to_string(), "E".to_string()),
            ("HybridZone".to_string(), "E".to_string()),
            ("Applier".to_string(), "EA".to_string()),
        ];
        let all_e = vec![
            ("Battery".to_string(), "E".to_string()),
            ("Detonator".to_string(), "E".to_string()),
            ("HybridZone".to_string(), "E".to_string()),
            ("Applier".to_string(), "E".to_string()),
        ];
        let all_a = vec![
            ("Battery".to_string(), "A".to_string()),
            ("Detonator".to_string(), "A".to_string()),
            ("HybridZone".to_string(), "A".to_string()),
            ("Applier".to_string(), "A".to_string()),
        ];

        assert!(profile.seed_bias(&sp_funnel, &signals) > profile.seed_bias(&all_e, &signals));
        assert!(profile.seed_bias(&all_e, &signals) > profile.seed_bias(&all_a, &signals));
        assert_eq!(profile.seed_bias(&sp_funnel, &TeamSignals::default()), 0);
    }

    #[test]
    fn test_adaptive_sp_bias_and_modifier_callback_scan() {
        let (mut sim, signals) = make_sim_and_signals();
        let profile = DotProfile;

        // With SP=3/5 and no active DoT from Applier yet:
        assert_eq!(profile.adaptive_sp_bias(&sim, "Detonator", &signals), 3);
        assert_eq!(profile.adaptive_sp_bias(&sim, "HybridZone", &signals), 2);
        assert_eq!(profile.adaptive_sp_bias(&sim, "Applier", &signals), 1);
        assert_eq!(profile.adaptive_sp_bias(&sim, "Battery", &signals), -1);

        // Once Applier already has an active DoT modifier on Boss and SP drops to 1:
        sim.world.sp.current_sp = 1;
        add_test_dot_modifier(
            &mut sim,
            "Boss",
            "Applier",
            "MAvatar_Test_DOT",
            5,
            &["STAT_DOT_Poison"],
        );

        assert_eq!(profile.adaptive_sp_bias(&sim, "Detonator", &signals), 3);
        assert_eq!(profile.adaptive_sp_bias(&sim, "Applier", &signals), -2);
        assert_eq!(profile.adaptive_sp_bias(&sim, "Battery", &signals), -2);

        // Verify modifier-callback scan picks up ByContainBehaviorFlag STAT_DOT.
        let mut ab = AbilityDef::default();
        let mut mdef = ModifierDef::default();
        mdef.callbacks_by_event.insert(
            "OnAfterAttack".to_string(),
            vec![CallbackDef {
                cb_idx: 0,
                event: "OnAfterAttack".to_string(),
                priority: 0,
                has_attack_damage: false,
                tasks: Arc::from(vec![json!({
                    "$type": "RPG.GameCore.ByContainBehaviorFlag",
                    "Flag": "STAT_DOT_Electric"
                })]),
                compiled_tasks: Arc::from([]),
            }],
        );
        ab.modifiers.insert("MTest".to_string(), mdef);
        Arc::make_mut(&mut sim.world.bundle)
            .abilities
            .insert("Mod_Ab".to_string(), ab);
        assert!(scan_ability(&sim, "Mod_Ab").has_dot_apply);
    }

    #[test]
    fn test_extra_lns_pairs_and_score_tie_break() {
        let (mut sim, signals) = make_sim_and_signals();
        let profile = DotProfile;

        let pairs = profile.extra_lns_pairs(&sim, &signals);
        assert!(pairs.contains(&("Applier".to_string(), "Detonator".to_string())));
        assert!(pairs.contains(&("HybridZone".to_string(), "Detonator".to_string())));
        assert!(pairs.contains(&("Battery".to_string(), "Detonator".to_string())));
        assert!(pairs.iter().all(|(a, b)| a != b));

        let m = dummy_metrics();
        let base_score = profile.score_tie_break(&sim, &m, &signals);

        // Adding active DoT modifier and extra SP headroom strictly raises tie-break score.
        add_test_dot_modifier(
            &mut sim,
            "Boss",
            "Detonator",
            "MCommon_DOT_Electric",
            1,
            &["STAT_DOT_Electric"],
        );
        sim.world.sp.current_sp = 5;
        let rich_score = profile.score_tie_break(&sim, &m, &signals);
        assert!(rich_score > base_score + 1.5);
    }

    #[test]
    fn test_scan_ability_follows_trigger_ability_and_templates() {
        let mut sim = TurnSimulator::default();
        let bundle = Arc::make_mut(&mut sim.world.bundle);
        bundle.abilities.insert(
            "Skill_P1".to_string(),
            make_dot_ability(
                "Skill_P1",
                vec![json!({
                    "$type": "RPG.GameCore.TriggerAbility",
                    "AbilityName": { "Value": "Skill_P2" }
                })],
            ),
        );
        bundle.abilities.insert(
            "Skill_P2".to_string(),
            make_dot_ability(
                "Skill_P2",
                vec![json!({
                    "$type": "RPG.GameCore.IncludeTaskListTemplate",
                    "Name": "Tpl_Detonate"
                })],
            ),
        );
        bundle.global_templates.insert(
            "Tpl_Detonate".to_string(),
            Arc::from(vec![json!({
                "$type": "RPG.GameCore.TriggerModifierCustomEvent",
                "DynamicKey": "DOT_TriggerRatio"
            })]),
        );

        let flags = scan_ability(&sim, "Skill_P1");
        assert!(flags.has_dot_detonate);
    }
}
