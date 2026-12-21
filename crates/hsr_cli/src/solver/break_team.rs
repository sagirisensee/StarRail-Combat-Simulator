//! Break / SuperBreak / Exo-Toughness archetype solver profile.
//!
//! 100% data- and mechanics-driven: derives all role classifications, break-timing anchors,
//! staggered team-advance (DDD) holds, Ult ordering, SP-economy seed bias, and AoE/BE ally
//! targeting strictly from [`TeamSignals`], live [`TurnSimulator`] entities/stats, and compiled
//! `ConfigAbility` definitions — zero hardcoded character names.

use crate::beam::HoldRule;
use crate::freerun::RolloutMetrics;
use crate::solver::archetype::{ArchetypeKind, ArchetypeProfile, TeamSignals};
use hsr_kernel::simulator::TurnSimulator;
use hsr_kernel::status::StatType;
use rustc_hash::FxHashSet;
use serde_json::Value;
use std::cmp::Ordering;

pub struct BreakProfile;

/// Action-value distance threshold below which an ally is considered "about to act"
/// (firing team-wide Action Advance here wastes nearly the entire advance on that ally).
const IMMINENT_TURN_DIST: f64 = 1500.0;

/// Maximum number of priority hold rules emitted per Ult-ready window to keep Beam branching tight.
const MAX_PRIORITY_HOLD_RULES: usize = 1;

#[derive(Default, Debug, Clone, Copy)]
struct AbilityRoleFlags {
    has_damage: bool,
    has_enabler: bool,
    has_team_aa: bool,
    has_self_aa: bool,
    is_aoe_or_multi: bool,
    has_summon_or_fua: bool,
}

fn is_dps_path(path: &str) -> bool {
    matches!(path, "destruction" | "hunt" | "erudition")
}

fn is_support_path(path: &str) -> bool {
    matches!(path, "harmony" | "nihility" | "abundance" | "preservation")
}

fn is_living_ally(sim: &TurnSimulator, name: &str) -> bool {
    sim.world.get_entity(name).is_some_and(|e| {
        !e.is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn is_living_enemy(e: &hsr_kernel::entity::Entity) -> bool {
    e.is_enemy
        && !e.is_countdown
        && !e.is_battle_event
        && !e.is_stage_controller
        && !e.is_departed
        && !e.is_dummy
        && (e.current_hp > 0.0 || e.is_infinite_hp)
}

/// Identifies primary Break DPS carriers (distinguishing them from high-BE Break supports/sustains).
fn primary_break_dps_set(signals: &TeamSignals) -> FxHashSet<String> {
    let mut dps: FxHashSet<String> = signals
        .break_dps_actors
        .iter()
        .filter(|name| {
            signals
                .actor_paths
                .get(*name)
                .is_some_and(|p| is_dps_path(p.as_str()))
        })
        .cloned()
        .collect();

    if !dps.is_empty() {
        return dps;
    }

    // Fallback when no Destruction/Hunt/Erudition unit is in `break_dps_actors`:
    // pick the highest-BE unit in `break_dps_actors` that is not a dedicated team-AA/FriendSelect support.
    let mut cands: Vec<(&str, f64)> = signals
        .break_dps_actors
        .iter()
        .filter(|name| {
            !signals.team_aa_actors.contains(*name)
                && !signals.friend_select_supports.contains(*name)
        })
        .map(|name| {
            let be = signals.actor_break_effect.get(name).copied().unwrap_or(0.0);
            (name.as_str(), be)
        })
        .collect();
    if cands.is_empty() {
        cands = signals
            .break_dps_actors
            .iter()
            .map(|name| {
                let be = signals.actor_break_effect.get(name).copied().unwrap_or(0.0);
                (name.as_str(), be)
            })
            .collect();
    }
    cands.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });
    if let Some((best, _)) = cands.first() {
        dps.insert((*best).to_string());
    }
    dps
}

fn is_primary_break_dps(actor: &str, signals: &TeamSignals) -> bool {
    primary_break_dps_set(signals).contains(actor)
}

fn is_support_role(actor: &str, signals: &TeamSignals) -> bool {
    if is_primary_break_dps(actor, signals) {
        return false;
    }
    signals
        .actor_paths
        .get(actor)
        .is_some_and(|p| is_support_path(p.as_str()))
        || signals.team_aa_actors.contains(actor)
        || signals.friend_select_supports.contains(actor)
}

fn effective_break_effect(sim: &TurnSimulator, name: &str, signals: &TeamSignals) -> f64 {
    let live = sim
        .world
        .calculate_entity_stat_ref(name, StatType::BreakEffect, false, None);
    if live.is_finite() && live >= 0.0 {
        live
    } else {
        sim.world
            .get_entity(name)
            .map(|e| e.base_break_effect)
            .or_else(|| signals.actor_break_effect.get(name).copied())
            .unwrap_or(0.0)
    }
}

fn effective_speed(sim: &TurnSimulator, name: &str) -> f64 {
    let live = sim
        .world
        .calculate_entity_stat_ref(name, StatType::Speed, false, None);
    if live.is_finite() && live > 1.0 {
        live
    } else {
        sim.world
            .get_entity(name)
            .map(|e| e.base_speed.max(1.0))
            .unwrap_or(100.0)
    }
}

fn is_actor_about_to_act(sim: &TurnSimulator, actor: &str) -> bool {
    sim.world
        .get_entity(actor)
        .is_some_and(|e| e.distance_remaining <= IMMINENT_TURN_DIST)
}

fn energy_gap(sim: &TurnSimulator, actor: &str) -> Option<f64> {
    sim.world
        .get_entity(actor)
        .map(|e| (e.max_energy - e.energy).max(0.0))
}

fn other_team_aa_ready(sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> bool {
    signals.team_aa_actors.iter().any(|other| {
        other != actor && is_living_ally(sim, other) && sim.can_cast_ultimate(other)
    })
}

fn json_field_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    match val {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => {
            for key in keys {
                if let Some(s) = map.get(*key).and_then(Value::as_str) {
                    return Some(s);
                }
            }
            None
        }
        _ => None,
    }
}

fn is_transform_modifier(m: &hsr_kernel::vm::modifier_engine::VmModifierInstance) -> bool {
    if m.is_halo {
        return false;
    }
    if m.behavior_flags.contains("Endurance") && m.name.ends_with("_Ultra") {
        return true;
    }
    // Generic detection for enhanced/transformation states that disable the regular Ult
    // via a linked halo sub-modifier (e.g. `*_DisableUltraSkill`).
    m.sub_modifier_links
        .iter()
        .any(|(_, sub_name, _)| sub_name.to_ascii_lowercase().contains("disableultra"))
}

fn has_active_transform_state(sim: &TurnSimulator, actor: &str) -> bool {
    sim.world
        .modifier_engine
        .by_owner
        .get(actor)
        .is_some_and(|uids| {
            uids.iter().any(|&uid| {
                sim.world
                    .modifier_engine
                    .get_modifier(uid)
                    .is_some_and(is_transform_modifier)
            })
        })
}

fn active_transform_states(sim: &TurnSimulator, exclude_actor: &str) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for e in &sim.world.entities {
        if e.is_enemy
            || e.is_countdown
            || e.is_battle_event
            || e.is_stage_controller
            || e.is_departed
            || e.name == exclude_actor
            || (!e.is_infinite_hp && e.current_hp <= 0.0)
        {
            continue;
        }
        if let Some(uids) = sim.world.modifier_engine.by_owner.get(&e.name) {
            for &uid in uids {
                if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                    if is_transform_modifier(m) {
                        out.push((e.name.clone(), uid));
                        break;
                    }
                }
            }
        }
    }
    out
}

fn scan_ability_role(sim: &TurnSimulator, ability_name: &str, flags: &mut AbilityRoleFlags) {
    let mut visited: FxHashSet<String> = FxHashSet::default();
    let mut visited_templates: FxHashSet<String> = FxHashSet::default();
    scan_ability_role_rec(sim, ability_name, flags, &mut visited, &mut visited_templates, 0);
}

fn scan_value_for_role_rec(
    sim: &TurnSimulator,
    v: &Value,
    flags: &mut AbilityRoleFlags,
    visited: &mut FxHashSet<String>,
    visited_templates: &mut FxHashSet<String>,
    hop_depth: usize,
    depth: usize,
    cur_ability: Option<&hsr_kernel::vm::ir::AbilityDef>,
) {
    if depth > 12 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for item in arr {
                scan_value_for_role_rec(
                    sim,
                    item,
                    flags,
                    visited,
                    visited_templates,
                    hop_depth,
                    depth + 1,
                    cur_ability,
                );
            }
        }
        Value::Object(map) => {
            if let Some(tt) = map
                .get("TargetType")
                .and_then(|tv| json_field_str(tv, &["Alias", "Value"]))
            {
                if tt.contains("AllEnemy")
                    || tt.contains("EnemyRow")
                    || tt.contains("Random")
                    || tt.contains("AllTeamMember")
                {
                    flags.is_aoe_or_multi = true;
                }
            }
            if let Some(t) = map.get("$type").and_then(Value::as_str) {
                match t {
                    "RPG.GameCore.TriggerAbility" => {
                        if hop_depth < 4 && visited.len() < 32 {
                            if let Some(ab_name) = map
                                .get("AbilityName")
                                .and_then(|av| json_field_str(av, &["Value"]))
                            {
                                let low = ab_name.to_ascii_lowercase();
                                if !low.contains("camera") && !low.contains("cutin") {
                                    scan_ability_role_rec(
                                        sim,
                                        ab_name,
                                        flags,
                                        visited,
                                        visited_templates,
                                        hop_depth + 1,
                                    );
                                }
                            }
                        }
                    }
                    "RPG.GameCore.IncludeTaskListTemplate" => {
                        if visited_templates.len() < 24 {
                            if let Some(tpl_name) = map
                                .get("Name")
                                .or_else(|| map.get("TemplateName"))
                                .and_then(|nv| json_field_str(nv, &["Value"]))
                            {
                                if visited_templates.insert(tpl_name.to_string()) {
                                    let tpl = cur_ability
                                        .and_then(|ab| ab.task_list_templates.get(tpl_name))
                                        .or_else(|| sim.world.bundle.global_templates.get(tpl_name));
                                    if let Some(tasks) = tpl {
                                        for task in tasks.iter() {
                                            scan_value_for_role_rec(
                                                sim,
                                                task,
                                                flags,
                                                visited,
                                                visited_templates,
                                                hop_depth,
                                                depth + 1,
                                                cur_ability,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "RPG.GameCore.DamageByAttackProperty"
                    | "RPG.GameCore.TriggerSuperBreak"
                    | "RPG.GameCore.SuperBreakDamage" => {
                        flags.has_damage = true;
                    }
                    "RPG.GameCore.AddRedStance"
                    | "RPG.GameCore.ModifyRedStance"
                    | "RPG.GameCore.AddWeakness"
                    | "RPG.GameCore.ModifyWeakness"
                    | "RPG.GameCore.SetWeakness"
                    | "RPG.GameCore.CreateBattleEvent" => {
                        flags.has_enabler = true;
                    }
                    "RPG.GameCore.ModifySPNew" | "RPG.GameCore.ModifySP" => {
                        if map
                            .get("TargetType")
                            .and_then(|tv| json_field_str(tv, &["Alias", "Value"]))
                            .is_some_and(|tt| {
                                tt.contains("AllTeamMember") || tt.contains("OtherTeamMember")
                            })
                        {
                            flags.has_enabler = true;
                        }
                    }
                    "RPG.GameCore.ModifyActionDelay" => {
                        if let Some(tt) = map
                            .get("TargetType")
                            .and_then(|tv| json_field_str(tv, &["Alias", "Value"]))
                        {
                            if tt.contains("AllTeamMember") || tt.contains("OtherTeamMember") {
                                flags.has_team_aa = true;
                            } else if tt == "Caster" {
                                flags.has_self_aa = true;
                            }
                        }
                    }
                    "RPG.GameCore.AddModifier" => {
                        if let Some(mname) = map
                            .get("ModifierName")
                            .and_then(|mv| json_field_str(mv, &["Value"]))
                        {
                            let ml = mname.to_ascii_lowercase();
                            if ml.contains("weak")
                                || ml.contains("def")
                                || ml.contains("vuln")
                                || ml.contains("res")
                                || ml.contains("field")
                                || ml.contains("zone")
                                || ml.contains("redstance")
                                || ml.contains("exotough")
                                || ml.contains("superbreak")
                                || ml.contains("breakdamage")
                                || ml.contains("buff")
                                || ml.contains("debuff")
                            {
                                flags.has_enabler = true;
                            }
                        }
                    }
                    "RPG.GameCore.CreateServant"
                    | "RPG.GameCore.TurnInsertAbility"
                    | "RPG.GameCore.TurnInsertAction" => {
                        flags.has_summon_or_fua = true;
                    }
                    _ => {}
                }
            }
            for val in map.values() {
                scan_value_for_role_rec(
                    sim,
                    val,
                    flags,
                    visited,
                    visited_templates,
                    hop_depth,
                    depth + 1,
                    cur_ability,
                );
            }
        }
        _ => {}
    }
}

fn scan_ability_role_rec(
    sim: &TurnSimulator,
    ability_name: &str,
    flags: &mut AbilityRoleFlags,
    visited: &mut FxHashSet<String>,
    visited_templates: &mut FxHashSet<String>,
    hop_depth: usize,
) {
    if ability_name.is_empty()
        || hop_depth > 4
        || visited.len() >= 32
        || !visited.insert(ability_name.to_string())
    {
        return;
    }
    let Some(ab) = sim.world.bundle.abilities.get(ability_name) else {
        return;
    };
    for task in ab.on_start.iter() {
        scan_value_for_role_rec(
            sim,
            task,
            flags,
            visited,
            visited_templates,
            hop_depth,
            0,
            Some(ab),
        );
    }
    for mdef in ab.modifiers.values() {
        for cbs in mdef.callbacks_by_event.values() {
            for cb in cbs {
                for task in cb.tasks.iter() {
                    scan_value_for_role_rec(
                        sim,
                        task,
                        flags,
                        visited,
                        visited_templates,
                        hop_depth,
                        0,
                        Some(ab),
                    );
                }
            }
        }
    }
}

fn ult_role_flags(sim: &TurnSimulator, actor: &str) -> AbilityRoleFlags {
    let mut flags = AbilityRoleFlags::default();
    if let Some(ss) = sim.skill_sets.get(actor) {
        scan_ability_role(sim, &ss.ult_ability, &mut flags);
    }
    if let Some(e) = sim.world.get_entity(actor) {
        if e.damaging_control_skills.contains("ControlSkill03")
            || e.damaging_control_skills.contains("Skill03")
        {
            flags.has_damage = true;
        }
    }
    flags
}

fn actor_is_aoe_or_summon(sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> bool {
    if signals.memosprite_owners.contains(actor) {
        return true;
    }
    if let Some(e) = sim.world.get_entity(actor) {
        if !e.summon_ids.is_empty() {
            return true;
        }
    }
    let has_owned_summon = sim.world.entities.iter().any(|e| {
        !e.is_enemy
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
            && e.master_name.as_deref() == Some(actor)
    });
    if has_owned_summon {
        return true;
    }
    let mut flags = AbilityRoleFlags::default();
    if let Some(ss) = sim.skill_sets.get(actor) {
        for ab_name in [
            ss.skill_ability.as_str(),
            ss.ult_ability.as_str(),
            ss.talent_ability.as_str(),
        ] {
            scan_ability_role(sim, ab_name, &mut flags);
        }
    }
    flags.is_aoe_or_multi || flags.has_summon_or_fua
}

/// Maximum toughness ratio for an unbroken major enemy to justify an `UntilAfterEnemyBreak`
/// hold anchor. Kept tight so Break Beam does not branch on distant breaks.
const BREAK_CANDIDATE_TOUGHNESS_RATIO: f64 = 0.35;

/// Find the highest-priority living unbroken enemy close enough to breaking to justify
/// an `UntilAfterEnemyBreak` hold anchor.
fn find_break_candidate_enemy(sim: &TurnSimulator, _signals: &TeamSignals) -> Option<String> {
    // Tight threshold strictly below 0.35 so `UntilAfterEnemyBreak` only branches when a major
    // enemy is genuinely about to break (avoids inflating Beam frontier on long fights).
    let threshold = BREAK_CANDIDATE_TOUGHNESS_RATIO;

    let has_major_enemy = sim.world.entities.iter().any(|e| {
        is_living_enemy(e)
            && !e.toughness_locked
            && e.max_toughness > 0.0
            && (e.is_boss
                || e.monster_rank.eq_ignore_ascii_case("Boss")
                || e.monster_rank.eq_ignore_ascii_case("BigBoss")
                || e.monster_rank.eq_ignore_ascii_case("Elite"))
    });

    let mut best: Option<(bool, f64, f64, f64, String)> = None;
    for e in &sim.world.entities {
        if !is_living_enemy(e) || e.toughness_locked || e.max_toughness <= 0.0 {
            continue;
        }
        // `beam.rs` treats `is_broken == true` as immediately satisfying `UntilAfterEnemyBreak`,
        // so anchoring onto an already-broken enemy (even with active Exo-Toughness) creates a
        // pure no-op hold branch that wastes Beam evals and frontier slots.
        if e.is_broken || e.current_toughness <= 0.0 {
            continue;
        }
        let is_major = e.is_boss
            || e.monster_rank.eq_ignore_ascii_case("Boss")
            || e.monster_rank.eq_ignore_ascii_case("BigBoss")
            || e.monster_rank.eq_ignore_ascii_case("Elite");
        // Never anchor an Ult hold to a trash minion when a boss or elite is alive.
        if has_major_enemy && !is_major {
            continue;
        }
        let ratio = (e.current_toughness / e.max_toughness).clamp(0.0, 1.0);
        if ratio >= threshold {
            continue;
        }
        let cand = (
            is_major,
            -ratio,
            e.base_max_hp,
            -e.distance_remaining,
            e.name.clone(),
        );
        let is_better = match &best {
            None => true,
            Some(prev) => {
                cand.0 > prev.0
                    || (cand.0 == prev.0
                        && (cand.1
                            .partial_cmp(&prev.1)
                            .unwrap_or(Ordering::Equal)
                            .then_with(|| {
                                cand.2.partial_cmp(&prev.2).unwrap_or(Ordering::Equal)
                            })
                            .then_with(|| {
                                cand.3.partial_cmp(&prev.3).unwrap_or(Ordering::Equal)
                            })
                            .then_with(|| prev.4.cmp(&cand.4))
                            == Ordering::Greater))
            }
        };
        if is_better {
            best = Some(cand);
        }
    }
    best.map(|b| b.4)
}

fn push_unique_rule(
    out: &mut Vec<(HoldRule, Option<String>)>,
    rule: HoldRule,
    target: Option<String>,
) {
    if out.len() >= MAX_PRIORITY_HOLD_RULES {
        return;
    }
    let item = (rule, target);
    if !out.contains(&item) {
        out.push(item);
    }
}

fn ult_priority_rank(sim: &TurnSimulator, actor: &str, ready: &[String], signals: &TeamSignals) -> u8 {
    let is_team_aa = signals.team_aa_actors.contains(actor);
    let is_dps = is_primary_break_dps(actor, signals);
    let flags = ult_role_flags(sim, actor);

    if is_team_aa {
        // Defer team-advance (DDD) ults to the end so enablers and Break DPS ults commit first.
        // Promote only if no Break DPS ult is currently ready AND a living Break DPS is not
        // about to act and needs energy/turn advancement.
        let dps_ult_ready = ready.iter().any(|r| is_primary_break_dps(r, signals));
        if !dps_ult_ready {
            let dps_needs_push = primary_break_dps_set(signals).iter().any(|d| {
                if !is_living_ally(sim, d) {
                    return false;
                }
                let dist = sim
                    .world
                    .get_entity(d)
                    .map(|e| e.distance_remaining)
                    .unwrap_or(0.0);
                let gap = energy_gap(sim, d).unwrap_or(999.0);
                dist > 2500.0 && ((gap > 0.0 && gap <= 20.0) || dist > 5000.0)
            });
            if dps_needs_push {
                return 1;
            }
        }
        return 4;
    }

    if !is_dps && !flags.has_damage {
        // Pure non-damage buff/debuff/field/implant/Exo-Toughness/energy ult first.
        return 0;
    }
    if !is_dps && flags.has_enabler {
        // Hybrid enabler + damage support ult (e.g. DEF shred / implant / Exo-Toughness).
        return 1;
    }
    if is_dps {
        return 2;
    }
    3
}

impl ArchetypeProfile for BreakProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Break
    }

    fn priority_hold_rules(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        upcoming: &[String],
        signals: &TeamSignals,
    ) -> Vec<(HoldRule, Option<String>)> {
        let mut out = Vec::new();
        if !is_living_ally(sim, actor) {
            return out;
        }
        let is_friend_sel = signals.friend_select_ult_actors.contains(actor);
        let is_team_aa = signals.team_aa_actors.contains(actor);
        let is_self_aa = signals.self_aa_actors.contains(actor);
        let dps_set = primary_break_dps_set(signals);

        let bind_ally = |target: &str| -> Option<String> {
            if is_friend_sel && target != actor {
                Some(target.to_string())
            } else {
                None
            }
        };

        // 1. Team-AA (DDD) stagger & carry-turn-commit guard.
        if is_team_aa {
            let dual_aa_ready = other_team_aa_ready(sim, actor, signals);
            let mut carry_cands: Vec<(f64, String)> = dps_set
                .iter()
                .filter(|name| name.as_str() != actor && is_living_ally(sim, name))
                .map(|name| {
                    let dist = sim
                        .world
                        .get_entity(name)
                        .map(|e| e.distance_remaining)
                        .unwrap_or(10000.0);
                    let spd = effective_speed(sim, name);
                    (dist / spd, name.clone())
                })
                .collect();
            carry_cands.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.1.cmp(&b.1))
            });

            if let Some((_, carry)) = carry_cands.first() {
                let is_upcoming_first = upcoming.first().map(String::as_str) == Some(carry.as_str());
                let carry_imminent = is_actor_about_to_act(sim, carry);

                // Avoid overlapping `beam.rs`'s guaranteed `UntilAfterActorTurn(upcoming[0], 1)`.
                if !is_upcoming_first {
                    let in_near_upcoming = upcoming
                        .iter()
                        .skip(1)
                        .take(3)
                        .any(|u| u == carry);
                    if in_near_upcoming || carry_imminent {
                        push_unique_rule(
                            &mut out,
                            HoldRule::UntilAfterActorTurn {
                                target_actor: carry.clone(),
                                remaining_target_turns: 1,
                                remaining_player_turns: 5,
                            },
                            bind_ally(carry),
                        );
                    }
                } else if dual_aa_ready {
                    // Two team-AA ults ready simultaneously: stagger one past the carry's 2nd turn.
                    push_unique_rule(
                        &mut out,
                        HoldRule::UntilAfterActorTurn {
                            target_actor: carry.clone(),
                            remaining_target_turns: 2,
                            remaining_player_turns: 6,
                        },
                        bind_ally(carry),
                    );
                }
            }

            // If two team-AA ults are ready and no carry stagger rule was emitted, stagger past `upcoming[1]`.
            if dual_aa_ready {
                if let Some(tgt2) = upcoming.get(1) {
                    push_unique_rule(
                        &mut out,
                        HoldRule::UntilAfterActorTurn {
                            target_actor: tgt2.clone(),
                            remaining_target_turns: 1,
                            remaining_player_turns: 5,
                        },
                        bind_ally(tgt2),
                    );
                }
            }

            // Anchor team-AA release right after an ally's timed Ult/transformation expires.
            for (st_actor, st_uid) in active_transform_states(sim, actor) {
                if out.len() >= MAX_PRIORITY_HOLD_RULES {
                    break;
                }
                push_unique_rule(
                    &mut out,
                    HoldRule::UntilStateEnd {
                        target_actor: st_actor.clone(),
                        modifier_uid: st_uid,
                        remaining_player_turns: 16,
                    },
                    bind_ally(&st_actor),
                );
            }
        } else if is_self_aa {
            // 2. Self-AA actor (e.g. Eagle 4pc or self-advance Ult): hold until right after own turn.
            let dist_rem = sim
                .world
                .get_entity(actor)
                .map(|e| e.distance_remaining)
                .unwrap_or(10000.0);
            if dist_rem < 9000.0 {
                push_unique_rule(
                    &mut out,
                    HoldRule::UntilAfterActorTurn {
                        target_actor: actor.to_string(),
                        remaining_target_turns: 1,
                        remaining_player_turns: 4,
                    },
                    None,
                );
            }
        }

        // 3. Break-timing anchor: hold burst/setup Ult until a near-break unbroken major enemy
        // breaks. Only emit on non-SuperBreak / non-ExoBreak teams (active SuperBreak/Exo teams
        // deal break-scaled damage every turn and gain little from delaying support Ults across
        // the Beam frontier), and skip for team-AA and self-AA/transform Break DPS ults.
        let ult_flags = ult_role_flags(sim, actor);
        let skip_break_hold = is_team_aa
            || signals.has_super_break
            || signals.has_exo_toughness
            || (dps_set.contains(actor)
                && (is_self_aa || ult_flags.has_self_aa || ult_flags.has_enabler));
        if out.len() < MAX_PRIORITY_HOLD_RULES && !skip_break_hold {
            if let Some(enemy_name) = find_break_candidate_enemy(sim, signals) {
                push_unique_rule(
                    &mut out,
                    HoldRule::UntilAfterEnemyBreak {
                        target_enemy: Some(enemy_name),
                        remaining_player_turns: 4,
                    },
                    None,
                );
            }
        }

        out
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
        let snapshot: Vec<String> = ready.clone();
        let mut keyed: Vec<(u8, f64, usize, String)> = ready
            .drain(..)
            .enumerate()
            .map(|(idx, name)| {
                let rank = ult_priority_rank(sim, &name, &snapshot, signals);
                let be = effective_break_effect(sim, &name, signals);
                (rank, -be, idx, name)
            })
            .collect();
        keyed.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal))
                .then_with(|| a.2.cmp(&b.2))
        });
        ready.extend(keyed.into_iter().map(|(_, _, _, name)| name));
    }

    fn seed_bias(&self, policies: &[(String, String)], signals: &TeamSignals) -> i32 {
        let dps_set = primary_break_dps_set(signals);
        let mut score = 0i32;
        let mut dps_uses_skill = false;
        let mut support_is_sp_positive = false;
        let mut aa_generates_energy = false;

        for (actor, pol) in policies {
            let p = pol.as_str();
            if dps_set.contains(actor) {
                match p {
                    "E" => {
                        score += 4;
                        dps_uses_skill = true;
                    }
                    "S" => {
                        score += 2;
                        dps_uses_skill = true;
                    }
                    "EA" => score += 1,
                    "AE" => {}
                    "EAA" | "AEA" => score -= 2,
                    "A" => score -= 4,
                    _ => {}
                }
            } else if signals.team_aa_actors.contains(actor)
                || signals.friend_select_supports.contains(actor)
            {
                match p {
                    "EAA" | "EA" => {
                        score += 3;
                        support_is_sp_positive = true;
                        aa_generates_energy = true;
                    }
                    "A" => {
                        score += 2;
                        support_is_sp_positive = true;
                    }
                    "S" => {
                        score += 2;
                        aa_generates_energy = true;
                    }
                    "AE" => {
                        score += 1;
                        aa_generates_energy = true;
                    }
                    "E" => {
                        score -= 1;
                        aa_generates_energy = true;
                    }
                    _ => {}
                }
            } else if is_support_role(actor, signals) {
                match p {
                    "A" => {
                        score += 2;
                        support_is_sp_positive = true;
                    }
                    "EAA" | "EA" => {
                        score += 2;
                        support_is_sp_positive = true;
                    }
                    "S" => score += 2,
                    "E" => score -= 2,
                    _ => {}
                }
            }
        }

        if dps_uses_skill && support_is_sp_positive {
            score += 2;
        }
        if aa_generates_energy && support_is_sp_positive {
            score += 1;
        }
        score
    }

    fn ally_target_candidates(
        &self,
        sim: &TurnSimulator,
        _actor: &str,
        _is_ult: bool,
        mut base: Vec<String>,
        signals: &TeamSignals,
    ) -> Vec<String> {
        if base.len() <= 1 {
            return base;
        }
        let dps_set = primary_break_dps_set(signals);
        let aoe_mode = signals.is_multi_wave || signals.has_infinite_enemy;
        let mut scored: Vec<(f64, usize, String)> = base
            .drain(..)
            .enumerate()
            .map(|(idx, name)| {
                let be = effective_break_effect(sim, &name, signals);
                let is_dps = dps_set.contains(&name);
                let is_aoe = actor_is_aoe_or_summon(sim, &name, signals);
                let transformed = has_active_transform_state(sim, &name);

                let mut s = be * 100.0;
                if is_dps {
                    s += 1000.0;
                    if transformed {
                        s += 50.0;
                    }
                } else if is_aoe {
                    // In multi-wave / PF encounters, keep high-frequency AoE/summon allies
                    // right beside Break DPS so weakness-ignore/BE buffs can target PF sweepers.
                    s += if signals.has_infinite_enemy {
                        980.0
                    } else if aoe_mode {
                        900.0
                    } else {
                        200.0
                    };
                }
                (s, idx, name)
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        scored.into_iter().map(|(_, _, name)| name).collect()
    }

    fn score_tie_break(
        &self,
        sim: &TurnSimulator,
        metrics: &RolloutMetrics,
        signals: &TeamSignals,
    ) -> f64 {
        let mut bonus = 0.0;
        // Favor SP headroom so Break DPS never starves in follow-up rotations.
        bonus += sim.world.sp.current_sp as f64 * 10.0;

        // Favor break progress and broken / Exo-Toughness-depleted enemies.
        for e in &sim.world.entities {
            if !is_living_enemy(e) || e.max_toughness <= 0.0 {
                continue;
            }
            if e.is_broken {
                bonus += 8.0;
                if e.red_stance_active && e.current_red_stance <= 0.0 {
                    bonus += 4.0;
                }
            } else {
                let progress = (1.0 - (e.current_toughness / e.max_toughness)).clamp(0.0, 1.0);
                bonus += progress * 5.0;
            }
        }

        // Slightly favor higher energy readiness on primary Break DPS and team-AA actors.
        let dps_set = primary_break_dps_set(signals);
        for name in dps_set.iter().chain(signals.team_aa_actors.iter()) {
            if let Some(e) = sim.world.get_entity(name) {
                if !e.is_departed && e.current_hp > 0.0 && e.max_energy > 0.0 {
                    bonus += (e.energy / e.max_energy).clamp(0.0, 1.0) * 2.0;
                }
            }
        }

        // Tiny deterministic nudge for cleared waves.
        bonus += metrics.wave_clear_avs.len() as f64 * 0.1;
        bonus
    }

    fn adaptive_sp_bias(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        signals: &TeamSignals,
    ) -> i32 {
        if is_primary_break_dps(actor, signals) {
            return 2;
        }
        if !is_support_role(actor, signals) {
            return 0;
        }
        let sp = sim.world.sp.current_sp;
        if sp <= 1 {
            return -1;
        }
        if sp >= 4 {
            if signals.team_aa_actors.contains(actor)
                || signals.friend_select_supports.contains(actor)
            {
                return 1;
            }
            if let Some(e) = sim.world.get_entity(actor) {
                if e.max_energy > 0.0 && e.energy / e.max_energy < 0.75 {
                    return 1;
                }
            }
            return 0;
        }
        // SP == 2 or 3: conserve SP when a living Break DPS is about to act before this support.
        if sp == 2 {
            let actor_dist = sim
                .world
                .get_entity(actor)
                .map(|e| e.distance_remaining)
                .unwrap_or(10000.0);
            let dps_soon = primary_break_dps_set(signals).iter().any(|d| {
                d != actor
                    && is_living_ally(sim, d)
                    && sim
                        .world
                        .get_entity(d)
                        .is_some_and(|e| e.distance_remaining <= actor_dist + 2000.0)
            });
            if dps_soon {
                return -1;
            }
        }
        0
    }

    fn extra_lns_pairs(
        &self,
        sim: &TurnSimulator,
        signals: &TeamSignals,
    ) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut push_pair = |a: &str, b: &str| {
            if a == b || pairs.len() >= 6 {
                return;
            }
            let p = (a.to_string(), b.to_string());
            if !pairs.contains(&p) {
                pairs.push(p);
            }
        };

        let mut aa_list: Vec<String> = signals
            .team_aa_actors
            .iter()
            .filter(|a| is_living_ally(sim, a))
            .cloned()
            .collect();
        aa_list.sort();

        let mut dps_list: Vec<String> = primary_break_dps_set(signals)
            .into_iter()
            .filter(|d| is_living_ally(sim, d))
            .collect();
        dps_list.sort();

        let mut sup_list: Vec<String> = signals
            .friend_select_supports
            .iter()
            .filter(|s| is_living_ally(sim, s) && !signals.team_aa_actors.contains(*s))
            .cloned()
            .collect();
        sup_list.sort();

        // Pair team-AA ults with primary Break DPS ults first.
        for aa in &aa_list {
            for dps in &dps_list {
                push_pair(aa, dps);
            }
        }
        // Pair dual team-AA actors to explore staggered DDD holds together.
        if aa_list.len() >= 2 {
            push_pair(&aa_list[0], &aa_list[1]);
            push_pair(&aa_list[1], &aa_list[0]);
        }
        // Pair FriendSelect supports with Break DPS.
        for sup in &sup_list {
            for dps in &dps_list {
                push_pair(sup, dps);
            }
        }

        pairs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsr_kernel::entity::{Entity, EntityId};
    use hsr_kernel::simulator::ActorSkillSet;
    use hsr_kernel::vm::ir::{AbilityDef, ModifierDef};
    use hsr_kernel::vm::modifier_engine::AddModifierParams;
    use rustc_hash::FxHashMap;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn make_ally(id: u32, name: &str, path: &str, be: f64, spd: f64, dist: f64, energy: f64) -> Entity {
        let mut e = Entity::new(EntityId(id), name, spd, 4000.0, false);
        e.avatar_base_type = path.to_string();
        e.base_break_effect = be;
        e.distance_remaining = dist;
        e.energy = energy;
        e.max_energy = 120.0;
        e.is_player_controlled = true;
        e
    }

    fn make_enemy(id: u32, name: &str, tough: f64, max_tough: f64, is_boss: bool) -> Entity {
        let mut e = Entity::new(EntityId(id), name, 100.0, 500_000.0, true);
        e.current_toughness = tough;
        e.max_toughness = max_tough;
        e.is_boss = is_boss;
        e
    }

    fn make_ability(name: &str, on_start: Vec<Value>) -> AbilityDef {
        AbilityDef {
            name: name.to_string(),
            on_start: on_start.into(),
            ..Default::default()
        }
    }

    fn build_break_sim() -> (TurnSimulator, TeamSignals) {
        let mut sim = TurnSimulator::new();
        let carry = make_ally(1, "Carry", "Warrior", 2.8, 160.0, 1200.0, 120.0);
        let sup_aa = make_ally(2, "SupAA", "Warlock", 2.0, 155.0, 3000.0, 120.0);
        let sup_en = make_ally(3, "SupEn", "Shaman", 1.8, 150.0, 4500.0, 120.0);
        let healer = make_ally(4, "Healer", "Priest", 1.6, 145.0, 6000.0, 60.0);
        let mut healer = healer;
        healer.summon_ids.push(999);
        let boss = make_enemy(10, "Boss", 30.0, 100.0, true);

        sim.world.add_entity(carry);
        sim.world.add_entity(sup_aa);
        sim.world.add_entity(sup_en);
        sim.world.add_entity(healer);
        sim.world.add_entity(boss);

        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "Carry_Ult".to_string(),
            make_ability(
                "Carry_Ult",
                vec![json!({"$type": "RPG.GameCore.DamageByAttackProperty", "FormulaType": "SuperBreak"})],
            ),
        );
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "SupAA_Ult".to_string(),
            make_ability(
                "SupAA_Ult",
                vec![
                    json!({"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": "AllTeamMember"}),
                    json!({"$type": "RPG.GameCore.AddRedStance"}),
                ],
            ),
        );
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "SupEn_Ult".to_string(),
            make_ability(
                "SupEn_Ult",
                vec![
                    json!({"$type": "RPG.GameCore.AddModifier", "ModifierName": "Zone_DefShred"}),
                    json!({"$type": "RPG.GameCore.ModifyWeakness"}),
                ],
            ),
        );
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "Healer_Ult".to_string(),
            make_ability(
                "Healer_Ult",
                vec![
                    json!({"$type": "RPG.GameCore.DamageByAttackProperty", "TargetType": "AllEnemy"}),
                ],
            ),
        );

        sim.skill_sets.insert("Carry".to_string(), ActorSkillSet::ally("Carry_A", "Carry_E", "Carry_Ult"));
        let mut ss_aa = ActorSkillSet::ally("SupAA_A", "SupAA_E", "SupAA_Ult");
        ss_aa.skill_target_infos.insert(
            "Skill02".to_string(),
            json!({"TargetType": "FriendSelect"}),
        );
        sim.skill_sets.insert("SupAA".to_string(), ss_aa);
        sim.skill_sets.insert("SupEn".to_string(), ActorSkillSet::ally("SupEn_A", "SupEn_E", "SupEn_Ult"));
        sim.skill_sets.insert("Healer".to_string(), ActorSkillSet::ally("Healer_A", "Healer_E", "Healer_Ult"));

        let sig = TeamSignals::from_sim(&sim, None);
        (sim, sig)
    }

    #[test]
    fn order_ready_ults_enabler_then_dps_then_team_aa_last() {
        let (sim, sig) = build_break_sim();
        let profile = BreakProfile;
        let mut ready = vec![
            "SupAA".to_string(),
            "Healer".to_string(),
            "Carry".to_string(),
            "SupEn".to_string(),
        ];
        profile.order_ready_ults(&sim, &mut ready, &sig);
        assert_eq!(ready[0], "SupEn", "non-damage enabler/field ult should go first");
        assert_eq!(ready[1], "Carry", "Break DPS ult should go before team-AA");
        assert_eq!(ready[ready.len() - 1], "SupAA", "team-AA (DDD) ult should go last");
    }

    #[test]
    fn order_ready_ults_promotes_team_aa_when_no_dps_ult_ready_and_carry_far() {
        let (mut sim, sig) = build_break_sim();
        if let Some(c) = sim.world.get_entity_mut("Carry") {
            c.energy = 105.0;
            c.distance_remaining = 6000.0;
        }
        let profile = BreakProfile;
        let mut ready = vec!["Healer".to_string(), "SupAA".to_string(), "SupEn".to_string()];
        profile.order_ready_ults(&sim, &mut ready, &sig);
        assert_eq!(ready[0], "SupEn", "pure enabler still leads");
        assert_eq!(ready[1], "SupAA", "team-AA promoted ahead of filler damage when carry needs energy/turn");
    }

    #[test]
    fn priority_hold_rules_staggers_dual_team_aa_and_anchors_break() {
        let (mut sim, mut sig) = build_break_sim();
        // Add a second team-AA support who is also ready to Ult right now.
        let sup_aa2 = make_ally(5, "SupAA2", "Shaman", 1.5, 140.0, 5000.0, 120.0);
        sim.world.add_entity(sup_aa2);
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "SupAA2_Ult".to_string(),
            make_ability(
                "SupAA2_Ult",
                vec![json!({"$type": "RPG.GameCore.ModifyActionDelay", "TargetType": "AllTeamMember"})],
            ),
        );
        sim.skill_sets.insert("SupAA2".to_string(), ActorSkillSet::ally("A", "E", "SupAA2_Ult"));
        sig.team_aa_actors.insert("SupAA2".to_string());

        let profile = BreakProfile;
        let upcoming = vec!["Carry".to_string(), "SupEn".to_string(), "Healer".to_string()];
        let rules = profile.priority_hold_rules(&sim, "SupAA", &upcoming, &sig);

        assert!(
            rules.iter().any(|(r, _)| matches!(
                r,
                HoldRule::UntilAfterActorTurn { target_actor, remaining_target_turns: 2, .. }
                if target_actor == "Carry"
            )),
            "expected dual-AA stagger rule past Carry's 2nd turn, got {rules:?}"
        );
        // Active SuperBreak / Exo-Toughness teams skip UntilAfterEnemyBreak.
        let sup_rules_sb = profile.priority_hold_rules(&sim, "SupEn", &upcoming, &sig);
        assert!(
            !sup_rules_sb
                .iter()
                .any(|(r, _)| matches!(r, HoldRule::UntilAfterEnemyBreak { .. })),
            "SuperBreak/Exo team should skip UntilAfterEnemyBreak, got {sup_rules_sb:?}"
        );
        // Classic non-SuperBreak / non-Exo Break teams get UntilAfterEnemyBreak below 0.35.
        let mut classic_sig = sig.clone();
        classic_sig.has_super_break = false;
        classic_sig.has_exo_toughness = false;
        let sup_rules_classic = profile.priority_hold_rules(&sim, "SupEn", &upcoming, &classic_sig);
        assert!(
            sup_rules_classic.iter().any(|(r, _)| matches!(
                r,
                HoldRule::UntilAfterEnemyBreak { target_enemy: Some(e), .. } if e == "Boss"
            )),
            "expected UntilAfterEnemyBreak anchor for Boss near break on classic Break SupEn, got {sup_rules_classic:?}"
        );
        // Team-AA support should not get UntilAfterEnemyBreak even on classic Break teams.
        let aa_rules_classic = profile.priority_hold_rules(&sim, "SupAA", &upcoming, &classic_sig);
        assert!(
            !aa_rules_classic
                .iter()
                .any(|(r, _)| matches!(r, HoldRule::UntilAfterEnemyBreak { .. })),
            "team-AA support should skip UntilAfterEnemyBreak, got {aa_rules_classic:?}"
        );
    }

    #[test]
    fn find_break_candidate_enemy_enforces_tight_threshold_and_skips_broken_exo() {
        let (mut sim, sig) = build_break_sim();
        // Exactly at 0.35 must NOT trigger (strictly < 0.35).
        if let Some(b) = sim.world.get_entity_mut("Boss") {
            b.current_toughness = 35.0;
            b.max_toughness = 100.0;
            b.is_broken = false;
            b.red_stance_active = false;
        }
        assert!(
            find_break_candidate_enemy(&sim, &sig).is_none(),
            "ratio == 0.35 should not trigger UntilAfterEnemyBreak"
        );
        // Healthy unbroken enemy with active red_stance must NOT bypass the threshold.
        if let Some(b) = sim.world.get_entity_mut("Boss") {
            b.current_toughness = 90.0;
            b.is_broken = false;
            b.red_stance_active = true;
            b.current_red_stance = 50.0;
            b.max_red_stance = 50.0;
        }
        assert!(
            find_break_candidate_enemy(&sim, &sig).is_none(),
            "active red_stance must not bypass toughness ratio threshold"
        );
        // Broken enemy with active Exo-Toughness must NOT trigger (no-op in beam.rs).
        if let Some(b) = sim.world.get_entity_mut("Boss") {
            b.current_toughness = 0.0;
            b.is_broken = true;
            b.red_stance_active = true;
            b.current_red_stance = 20.0;
            b.max_red_stance = 50.0;
        }
        assert!(
            find_break_candidate_enemy(&sim, &sig).is_none(),
            "already-broken enemy with Exo-Toughness should not trigger UntilAfterEnemyBreak"
        );
        // Unbroken enemy strictly below 0.35 should trigger.
        if let Some(b) = sim.world.get_entity_mut("Boss") {
            b.current_toughness = 34.0;
            b.is_broken = false;
            b.red_stance_active = false;
        }
        assert_eq!(
            find_break_candidate_enemy(&sim, &sig).as_deref(),
            Some("Boss"),
            "unbroken boss strictly below 0.35 should trigger UntilAfterEnemyBreak"
        );
    }

    #[test]
    fn priority_hold_rules_adds_carry_after_turn_when_not_first_and_state_end() {
        let (mut sim, sig) = build_break_sim();
        // Register an active transform state (`Endurance` + `_Ultra`) on Carry.
        let mut mdef = ModifierDef::default();
        mdef.name = "Carry_Ultra".to_string();
        mdef.behavior_flags.insert("Endurance".to_string());
        let mut ab = AbilityDef {
            name: "Carry_Ult".to_string(),
            ..Default::default()
        };
        ab.modifiers.insert("Carry_Ultra".to_string(), mdef);
        Arc::make_mut(&mut sim.world.bundle)
            .abilities
            .insert("Carry_Ult".to_string(), ab);
        let outcome = sim
            .world
            .modifier_engine
            .add_modifier(
                &sim.world.bundle,
                AddModifierParams {
                    owner_id: "Carry",
                    caster_id: "Carry",
                    mod_name: "Carry_Ultra",
                    ability_name: "Carry_Ult",
                    reference_mod_name: "",
                    life_time: None,
                    count: None,
                    max_layer: None,
                    halo_parent_uid: None,
                    resolved_dynamics: FxHashMap::default(),
                    custom_strings: FxHashMap::default(),
                    is_layer_add: false,
                    current_turn_entity: Some("Carry"),
                    current_turn_id: 1,
                },
                |_| 0.0,
            )
            .expect("insert Carry_Ultra modifier");
        let mod_uid = outcome.uid;

        let profile = BreakProfile;
        // SupEn acts before Carry, and Carry is 2nd in upcoming; capped at MAX_PRIORITY_HOLD_RULES (1).
        let upcoming = vec!["SupEn".to_string(), "Carry".to_string(), "Healer".to_string()];
        let rules = profile.priority_hold_rules(&sim, "SupAA", &upcoming, &sig);
        assert_eq!(rules.len(), MAX_PRIORITY_HOLD_RULES);
        assert!(
            rules.iter().any(|(r, _)| matches!(
                r,
                HoldRule::UntilAfterActorTurn { target_actor, remaining_target_turns: 1, .. }
                if target_actor == "Carry"
            )),
            "expected UntilAfterActorTurn(Carry, 1) when Carry is not upcoming[0], got {rules:?}"
        );
        // When Carry IS upcoming[0] (no stagger rule needed), team-AA emits UntilStateEnd.
        let upcoming_carry_first =
            vec!["Carry".to_string(), "SupEn".to_string(), "Healer".to_string()];
        let state_rules = profile.priority_hold_rules(&sim, "SupAA", &upcoming_carry_first, &sig);
        assert!(
            state_rules.iter().any(|(r, _)| matches!(
                r,
                HoldRule::UntilStateEnd { target_actor, modifier_uid, .. }
                if target_actor == "Carry" && *modifier_uid == mod_uid
            )),
            "expected UntilStateEnd(Carry, {mod_uid}) when Carry is upcoming[0], got {state_rules:?}"
        );
        // Non-AA Break support should not emit UntilStateEnd (avoids bloating Beam frontier).
        let sup_en_rules = profile.priority_hold_rules(&sim, "SupEn", &upcoming_carry_first, &sig);
        assert!(
            !sup_en_rules
                .iter()
                .any(|(r, _)| matches!(r, HoldRule::UntilStateEnd { .. })),
            "non-AA Break support should not emit UntilStateEnd, got {sup_en_rules:?}"
        );
    }

    #[test]
    fn seed_bias_prefers_sp_positive_supports_and_dps_skill() {
        let (_sim, sig) = build_break_sim();
        let profile = BreakProfile;
        let good = vec![
            ("Carry".to_string(), "E".to_string()),
            ("SupAA".to_string(), "EAA".to_string()),
            ("SupEn".to_string(), "A".to_string()),
            ("Healer".to_string(), "A".to_string()),
        ];
        let bad = vec![
            ("Carry".to_string(), "A".to_string()),
            ("SupAA".to_string(), "E".to_string()),
            ("SupEn".to_string(), "E".to_string()),
            ("Healer".to_string(), "E".to_string()),
        ];
        assert!(profile.seed_bias(&good, &sig) > profile.seed_bias(&bad, &sig));
    }

    #[test]
    fn ally_target_candidates_prioritizes_be_dps_and_aoe_summon_in_multi_wave() {
        let (sim, mut sig) = build_break_sim();
        let profile = BreakProfile;
        let base = vec![
            "SupEn".to_string(),
            "Healer".to_string(),
            "Carry".to_string(),
        ];

        sig.is_multi_wave = false;
        sig.has_infinite_enemy = false;
        let st_order = profile.ally_target_candidates(&sim, "SupAA", false, base.clone(), &sig);
        assert_eq!(st_order[0], "Carry", "highest-BE Break DPS first in ST");

        sig.is_multi_wave = true;
        let mw_order = profile.ally_target_candidates(&sim, "SupAA", false, base.clone(), &sig);
        assert_eq!(mw_order[0], "Carry");
        assert_eq!(
            mw_order[1], "Healer",
            "summon/AoE sweeper should rank immediately after Break DPS in multi-wave"
        );
    }

    #[test]
    fn score_tie_break_favors_sp_headroom_and_break_progress() {
        let (mut sim1, sig) = build_break_sim();
        let (mut sim2, _) = build_break_sim();
        sim1.world.sp.current_sp = 5;
        if let Some(b) = sim1.world.get_entity_mut("Boss") {
            b.is_broken = true;
            b.current_toughness = 0.0;
        }
        sim2.world.sp.current_sp = 1;
        if let Some(b) = sim2.world.get_entity_mut("Boss") {
            b.is_broken = false;
            b.current_toughness = 90.0;
        }
        let metrics = RolloutMetrics {
            policies: Vec::new(),
            victory: true,
            defeat: false,
            final_av: 200.0,
            final_cycle: 1,
            final_wave: 2,
            wave_clear_avs: vec![90.0],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 10,
            total_actions: 20,
            ult_count: 5,
            player_damage: 1000.0,
            player_hits: 10,
            total_damage: 1000.0,
            dpav100: 500.0,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        };
        let profile = BreakProfile;
        assert!(
            profile.score_tie_break(&sim1, &metrics, &sig)
                > profile.score_tie_break(&sim2, &metrics, &sig)
        );
    }

    #[test]
    fn adaptive_sp_bias_and_extra_lns_pairs() {
        let (mut sim, sig) = build_break_sim();
        let profile = BreakProfile;

        sim.world.sp.current_sp = 1;
        assert!(profile.adaptive_sp_bias(&sim, "Carry", &sig) > 0);
        assert!(profile.adaptive_sp_bias(&sim, "SupAA", &sig) < 0);
        assert!(profile.adaptive_sp_bias(&sim, "Healer", &sig) < 0);

        sim.world.sp.current_sp = 5;
        assert!(profile.adaptive_sp_bias(&sim, "SupAA", &sig) > 0);

        let pairs = profile.extra_lns_pairs(&sim, &sig);
        assert!(
            pairs.contains(&("SupAA".to_string(), "Carry".to_string())),
            "expected (SupAA, Carry) LNS pair, got {pairs:?}"
        );
    }

    #[test]
    fn handles_object_encoded_ability_fields_and_ignores_minion_break_when_boss_alive() {
        let mut sim = TurnSimulator::new();
        let carry = make_ally(1, "Carry", "Warrior", 2.8, 160.0, 1200.0, 120.0);
        let sup_en = make_ally(2, "SupEn", "Shaman", 1.8, 150.0, 4000.0, 120.0);
        let sup_aa = make_ally(3, "SupAA", "Warlock", 2.0, 155.0, 3000.0, 120.0);
        let boss = make_enemy(10, "Boss", 95.0, 100.0, true);
        let minion = make_enemy(11, "Minion", 5.0, 100.0, false);
        sim.world.add_entity(carry);
        sim.world.add_entity(sup_en);
        sim.world.add_entity(sup_aa);
        sim.world.add_entity(boss);
        sim.world.add_entity(minion);

        // Object-encoded ModifierName & TargetType matching real TurnBasedGameData JSON.
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "SupEn_Ult".to_string(),
            make_ability(
                "SupEn_Ult",
                vec![json!({
                    "$type": "RPG.GameCore.AddModifier",
                    "ModifierName": {"Value": "MTest_BreakDamageUp"},
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}
                })],
            ),
        );
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "SupAA_Ult".to_string(),
            make_ability(
                "SupAA_Ult",
                vec![json!({
                    "$type": "RPG.GameCore.ModifyActionDelay",
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllTeamMember"}
                })],
            ),
        );
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "Carry_Ult".to_string(),
            make_ability(
                "Carry_Ult",
                vec![json!({
                    "$type": "RPG.GameCore.ModifyActionDelay",
                    "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"}
                })],
            ),
        );
        sim.skill_sets
            .insert("Carry".to_string(), ActorSkillSet::ally("A", "E", "Carry_Ult"));
        sim.skill_sets
            .insert("SupEn".to_string(), ActorSkillSet::ally("A", "E", "SupEn_Ult"));
        sim.skill_sets
            .insert("SupAA".to_string(), ActorSkillSet::ally("A", "E", "SupAA_Ult"));

        let sig = TeamSignals::from_sim(&sim, None);
        assert!(sig.team_aa_actors.contains("SupAA"), "object-encoded AllTeamMember detected");
        assert!(sig.self_aa_actors.contains("Carry"), "object-encoded Caster detected");
        assert!(
            find_break_candidate_enemy(&sim, &sig).is_none(),
            "should not anchor break hold onto trash Minion while healthy Boss is alive"
        );

        let flags = ult_role_flags(&sim, "SupEn");
        assert!(flags.has_enabler, "object-encoded BreakDamageUp modifier should mark enabler");
        assert!(flags.is_aoe_or_multi, "object-encoded AllEnemy should mark AoE");

        // Register a non-`_Ultra` transformation state that disables Ultra via linked halo sub-modifier.
        let mut mdef = ModifierDef::default();
        mdef.name = "Carry_EnhancedMode".to_string();
        let mut ab = AbilityDef {
            name: "Carry_Ult".to_string(),
            ..Default::default()
        };
        ab.modifiers.insert("Carry_EnhancedMode".to_string(), mdef);
        Arc::make_mut(&mut sim.world.bundle)
            .abilities
            .insert("Carry_Ult".to_string(), ab);
        let outcome = sim
            .world
            .modifier_engine
            .add_modifier(
                &sim.world.bundle,
                AddModifierParams {
                    owner_id: "Carry",
                    caster_id: "Carry",
                    mod_name: "Carry_EnhancedMode",
                    ability_name: "Carry_Ult",
                    reference_mod_name: "",
                    life_time: None,
                    count: None,
                    max_layer: None,
                    halo_parent_uid: None,
                    resolved_dynamics: FxHashMap::default(),
                    custom_strings: FxHashMap::default(),
                    is_layer_add: false,
                    current_turn_entity: Some("Carry"),
                    current_turn_id: 1,
                },
                |_| 0.0,
            )
            .expect("insert Carry_EnhancedMode");
        sim.world.modifier_engine.record_sub_modifier_link(
            outcome.uid,
            "Carry".to_string(),
            "MTest_DisableUltraSkill".to_string(),
            999,
        );
        assert!(
            has_active_transform_state(&sim, "Carry"),
            "DisableUltraSkill halo link should identify active transform state"
        );
    }

    #[test]
    fn scan_ability_role_follows_phase01_trigger_ability_to_phase02() {
        let mut sim = TurnSimulator::new();
        let sup = make_ally(1, "Sup", "Warlock", 1.8, 150.0, 4000.0, 120.0);
        sim.world.add_entity(sup);

        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "Sup_Skill03_Phase01".to_string(),
            make_ability(
                "Sup_Skill03_Phase01",
                vec![
                    json!({
                        "$type": "RPG.GameCore.TriggerAbility",
                        "AbilityName": {"Value": "Sup_Skill03_Camera"}
                    }),
                    json!({
                        "$type": "RPG.GameCore.TriggerAbility",
                        "AbilityName": {"Value": "Sup_Skill03_Phase02"}
                    }),
                ],
            ),
        );
        Arc::make_mut(&mut sim.world.bundle).abilities.insert(
            "Sup_Skill03_Phase02".to_string(),
            make_ability(
                "Sup_Skill03_Phase02",
                vec![
                    json!({
                        "$type": "RPG.GameCore.AddModifier",
                        "ModifierName": {"Value": "MSup_BreakDamageUp"},
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}
                    }),
                    json!({
                        "$type": "RPG.GameCore.DamageByAttackProperty",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "AllEnemy"}
                    }),
                ],
            ),
        );
        sim.skill_sets.insert(
            "Sup".to_string(),
            ActorSkillSet::ally("A", "E", "Sup_Skill03_Phase01"),
        );

        let flags = ult_role_flags(&sim, "Sup");
        assert!(flags.has_enabler, "Phase02 enabler modifier must be detected through Phase01");
        assert!(flags.has_damage, "Phase02 damage must be detected through Phase01");
        assert!(flags.is_aoe_or_multi, "Phase02 AllEnemy must be detected through Phase01");
    }
}
