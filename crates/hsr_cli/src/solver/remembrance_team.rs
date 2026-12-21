//! Remembrance / Memosprite / Team-Energy-Activation archetype solver profile.
//!
//! 100% data- and mechanics-driven: relies strictly on [`TeamSignals`], live
//! [`TurnSimulator`] entity flags/stats, skill SP deltas, and compiled `ConfigAbility`
//! task inspection — zero hardcoded character names.

use crate::beam::{HoldRule, UltChoice, UltDecision};
use crate::freerun::RolloutMetrics;
use crate::solver::archetype::{
    ArchetypeKind, ArchetypeProfile, BeamNodeView, FrontierKey, TeamSignals,
};
use hsr_kernel::simulator::TurnSimulator;
use hsr_kernel::status::StatType;
use rustc_hash::FxHashSet;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

pub struct RemembranceProfile;

/// Compute a stable 64-bit hash for frontier deduplication tags.
fn tag_hash(domain: u64, actor: &str, bucket: i64) -> u64 {
    let mut h = DefaultHasher::new();
    domain.hash(&mut h);
    actor.hash(&mut h);
    bucket.hash(&mut h);
    h.finish()
}

/// True when `e` is a living controllable player avatar (not enemy, summon, countdown, etc.).
fn is_living_player_avatar(sim: &TurnSimulator, name: &str) -> bool {
    sim.world.get_entity(name).is_some_and(|e| {
        !e.is_enemy
            && !e.is_memosprite
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

/// True when `e` is a living player memosprite.
fn is_living_player_memosprite(e: &hsr_kernel::entity::Entity) -> bool {
    !e.is_enemy
        && e.is_memosprite
        && !e.is_departed
        && !e.is_countdown
        && !e.is_battle_event
        && (e.current_hp > 0.0 || e.is_infinite_hp)
}

/// Estimate an entity's remaining AV until its next turn using live effective Speed.
fn entity_eta_av(sim: &TurnSimulator, e: &hsr_kernel::entity::Entity) -> f64 {
    let eff_spd = sim
        .world
        .calculate_entity_stat_ref(&e.name, StatType::Speed, false, None);
    let spd = if eff_spd.is_finite() && eff_spd > 1.0 {
        eff_spd
    } else {
        e.base_speed.max(1.0)
    };
    e.distance_remaining.max(0.0) / spd
}

/// Return living player memosprites sorted by ascending ETA (soonest to act/depart first).
fn living_memosprites_by_eta(sim: &TurnSimulator) -> Vec<(String, Option<String>)> {
    let mut cands: Vec<(f64, String, Option<String>)> = sim
        .world
        .entities
        .iter()
        .filter(|e| is_living_player_memosprite(e))
        .map(|e| (entity_eta_av(sim, e), e.name.clone(), e.master_name.clone()))
        .collect();
    cands.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    cands.into_iter().map(|(_, n, m)| (n, m)).collect()
}

/// Return `true` when `owner` currently has at least one living player memosprite on field.
fn owner_has_living_memosprite(sim: &TurnSimulator, owner: &str) -> bool {
    sim.world
        .entities
        .iter()
        .any(|e| is_living_player_memosprite(e) && e.master_name.as_deref() == Some(owner))
}

#[derive(Default)]
struct UltTaskFlags {
    has_heal: bool,
    has_damage: bool,
    has_buff_or_debuff: bool,
}

fn json_str_field(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => map
            .get("Value")
            .and_then(Value::as_str)
            .or_else(|| map.get("Alias").and_then(Value::as_str)),
        _ => None,
    }
}

fn scan_tasks_for_ult_role(
    v: &Value,
    flags: &mut UltTaskFlags,
    pending_abilities: &mut Vec<String>,
    pending_templates: &mut Vec<String>,
    depth: usize,
) {
    if depth > 12 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for item in arr {
                scan_tasks_for_ult_role(item, flags, pending_abilities, pending_templates, depth + 1);
            }
        }
        Value::Object(map) => {
            if let Some(t) = map.get("$type").and_then(Value::as_str) {
                match t {
                    "RPG.GameCore.TriggerAbility" => {
                        if let Some(aname) = map.get("AbilityName").and_then(json_str_field) {
                            let low = aname.to_ascii_lowercase();
                            if !low.contains("camera") && !low.contains("cutin") {
                                pending_abilities.push(aname.to_string());
                            }
                        }
                    }
                    "RPG.GameCore.IncludeTaskListTemplate" => {
                        if let Some(tname) = map.get("Name").and_then(json_str_field) {
                            pending_templates.push(tname.to_string());
                        }
                    }
                    "RPG.GameCore.HealHP" => flags.has_heal = true,
                    "RPG.GameCore.DamageByAttackProperty" => flags.has_damage = true,
                    "RPG.GameCore.AddModifier"
                    | "RPG.GameCore.ModifyActionDelay"
                    | "RPG.GameCore.ModifySPNew"
                    | "RPG.GameCore.ModifySP" => flags.has_buff_or_debuff = true,
                    _ => {}
                }
            }
            for val in map.values() {
                scan_tasks_for_ult_role(val, flags, pending_abilities, pending_templates, depth + 1);
            }
        }
        _ => {}
    }
}

fn inspect_ability_role_rec(
    sim: &TurnSimulator,
    ability_name: &str,
    flags: &mut UltTaskFlags,
    visited_abilities: &mut FxHashSet<String>,
    visited_templates: &mut FxHashSet<String>,
    hop_depth: usize,
) {
    if ability_name.is_empty()
        || hop_depth > 4
        || visited_abilities.len() >= 16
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
        scan_tasks_for_ult_role(t, flags, &mut pending_abilities, &mut pending_templates, 0);
    }
    while let Some(tname) = pending_templates.pop() {
        if visited_templates.len() >= 16 || !visited_templates.insert(tname.clone()) {
            continue;
        }
        let tpl = ab
            .task_list_templates
            .get(&tname)
            .or_else(|| sim.world.bundle.global_templates.get(&tname));
        if let Some(tasks) = tpl {
            for t in tasks.iter() {
                scan_tasks_for_ult_role(t, flags, &mut pending_abilities, &mut pending_templates, 0);
            }
        }
    }
    for next_ab in pending_abilities {
        inspect_ability_role_rec(
            sim,
            &next_ab,
            flags,
            visited_abilities,
            visited_templates,
            hop_depth + 1,
        );
    }
}

fn inspect_ability_role(sim: &TurnSimulator, ability_name: &str) -> UltTaskFlags {
    let mut flags = UltTaskFlags::default();
    let mut visited_abilities = FxHashSet::default();
    let mut visited_templates = FxHashSet::default();
    inspect_ability_role_rec(
        sim,
        ability_name,
        &mut flags,
        &mut visited_abilities,
        &mut visited_templates,
        0,
    );
    flags
}

/// True when `actor` acts as a healer/sustain based on path, outgoing healing stat, or compiled
/// Skill/Ult `HealHP` tasks (handles Remembrance-path healers generically).
fn is_sustain_or_healer(sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> bool {
    if let Some(path) = signals.actor_paths.get(actor) {
        if path == "abundance" || path == "preservation" {
            return true;
        }
    }
    if let Some(e) = sim.world.get_entity(actor) {
        if e.base_outgoing_healing > 0.05 {
            return true;
        }
    }
    if let Some(ss) = sim.skill_sets.get(actor) {
        let sk_flags = inspect_ability_role(sim, &ss.skill_ability);
        let ult_flags = inspect_ability_role(sim, &ss.ult_ability);
        if sk_flags.has_heal || ult_flags.has_heal {
            return true;
        }
    }
    false
}

/// True when `actor` is a buff/debuff/vuln/zone support whose Ult primarily enables allies
/// rather than acting as a pure burst DPS cast.
fn is_support_or_debuff_ult(sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> bool {
    if signals.friend_select_ult_actors.contains(actor) {
        return true;
    }
    if let Some(path) = signals.actor_paths.get(actor) {
        if path == "harmony" || path == "nihility" {
            return true;
        }
    }
    if let Some(ss) = sim.skill_sets.get(actor) {
        let ult_flags = inspect_ability_role(sim, &ss.ult_ability);
        if (ult_flags.has_buff_or_debuff || ult_flags.has_heal) && !ult_flags.has_damage {
            return true;
        }
    }
    false
}

/// Current energy fill ratio in `[0.0, 1.0]` (or `0.0` when `max_energy <= 0.0`).
fn energy_ratio(sim: &TurnSimulator, actor: &str) -> f64 {
    sim.world
        .get_entity(actor)
        .filter(|e| e.max_energy > 0.0)
        .map(|e| (e.energy / e.max_energy).clamp(0.0, 1.0))
        .unwrap_or(0.0)
}

/// True when `actor` is a `memosprite_owner` that is NOT primarily a healer/sustain.
fn is_non_sustain_memo_owner(sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> bool {
    signals.memosprite_owners.contains(actor) && !is_sustain_or_healer(sim, actor, signals)
}

/// Returns `(actor, av_tenths, same_av_streak, total_trivial_holds)` when the last decision
/// is a trivial `HoldRule::NextTurn` hold.
fn trailing_next_turn_hold_stats(decisions: &[UltDecision]) -> Option<(&str, i64, usize, usize)> {
    let last = decisions.last()?;
    if last.choice != UltChoice::Hold || !matches!(last.hold_rule, None | Some(HoldRule::NextTurn))
    {
        return None;
    }
    let last_av_tenths = (last.av * 10.0).round() as i64;
    let same_av_streak = decisions
        .iter()
        .rev()
        .take_while(|d| {
            d.choice == UltChoice::Hold
                && matches!(d.hold_rule, None | Some(HoldRule::NextTurn))
                && (d.av * 10.0).round() as i64 == last_av_tenths
        })
        .count();
    let total_trivial = decisions
        .iter()
        .filter(|d| {
            d.choice == UltChoice::Hold && matches!(d.hold_rule, None | Some(HoldRule::NextTurn))
        })
        .count();
    Some((last.actor.as_str(), last_av_tenths, same_av_streak, total_trivial))
}

impl ArchetypeProfile for RemembranceProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Remembrance
    }

    fn priority_hold_rules(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        upcoming: &[String],
        signals: &TeamSignals,
    ) -> Vec<(HoldRule, Option<String>)> {
        let mut out: Vec<(HoldRule, Option<String>)> = Vec::new();
        let is_activator = signals.team_energy_activators.contains(actor);
        let is_memo_owner = signals.memosprite_owners.contains(actor);
        let is_sustain = is_sustain_or_healer(sim, actor, signals);
        let is_support_ult = is_support_or_debuff_ult(sim, actor, signals);
        let is_friend_sel_ult = signals.friend_select_ult_actors.contains(actor);

        let memos = living_memosprites_by_eta(sim);

        // 1. Memosprite lifecycle anchor (`UntilAfterMemospriteTurn`) — never emitted by base
        //    `beam.rs`. Keep surgical so 4-Remembrance teams don't explode branching factor:
        //    emit for `team_energy_activators` (refill right after memo acts/departs) or when
        //    the soonest living memosprite is already imminent (`eta <= 0.35` AV).
        if let Some((soonest_memo, _)) = memos.first() {
            let imminent = sim
                .world
                .get_entity(soonest_memo)
                .is_some_and(|e| entity_eta_av(sim, e) <= 0.35);
            if is_activator || (imminent && (is_sustain || is_support_ult)) {
                out.push((
                    HoldRule::UntilAfterMemospriteTurn {
                        target_memosprite: Some(soonest_memo.clone()),
                        remaining_player_turns: if is_activator { 6 } else { 4 },
                    },
                    None,
                ));
            }
        }

        // 2. `UntilBeforeActorTurn` for memosprite owners beyond `upcoming[0]`
        //    (base `beam.rs` already covers `upcoming[0]`): emit ONLY for pure non-memosprite
        //    support/debuff/sustain ults so vuln/buff lands before the memosprite owner's turn
        //    without multiplying anchors across every actor in all-Remembrance teams.
        if out.is_empty() && !is_memo_owner && (is_support_ult || is_sustain) {
            if let Some(target) = upcoming.iter().skip(1).find(|cand| {
                cand.as_str() != actor
                    && is_living_player_avatar(sim, cand)
                    && signals.memosprite_owners.contains(cand.as_str())
            }) {
                out.push((
                    HoldRule::UntilBeforeActorTurn {
                        target_actor: target.clone(),
                        remaining_player_turns: 5,
                    },
                    None,
                ));
            }
        }

        // 3. Delayed `team_energy_activator` anchor: avoid dumping team energy while the next
        //    ally is already near full energy; hold until it acts & dumps its ult (double-ult).
        if out.is_empty() && is_activator {
            let preferred_target = if is_friend_sel_ult {
                upcoming
                    .iter()
                    .find(|c| {
                        c.as_str() != actor
                            && is_living_player_avatar(sim, c)
                            && is_non_sustain_memo_owner(sim, c, signals)
                    })
                    .cloned()
            } else {
                None
            };

            if let Some(first_up) = upcoming.first() {
                if !signals.team_aa_actors.contains(actor)
                    && is_living_player_avatar(sim, first_up)
                    && energy_ratio(sim, first_up) >= 0.75
                {
                    let rule = HoldRule::UntilAfterActorTurn {
                        target_actor: first_up.clone(),
                        remaining_target_turns: 2,
                        remaining_player_turns: 6,
                    };
                    out.push((rule, preferred_target));
                }
            }
        }

        // Hard cap at 1 extra high-value anchor per (sim, actor) window to prevent eval blowup.
        out.truncate(1);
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

        // Determine whether non-activator allies are near full energy or already ready to cast
        // at the same AV — if so, delay `team_energy_activators` until after allies dump ults.
        let non_activator_ratios: Vec<f64> = sim
            .world
            .entities
            .iter()
            .filter(|e| {
                !e.is_enemy
                    && !e.is_memosprite
                    && !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_stage_controller
                    && !e.is_departed
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                    && !signals.team_energy_activators.contains(&e.name)
            })
            .filter_map(|e| (e.max_energy > 0.0).then_some((e.energy / e.max_energy).clamp(0.0, 1.0)))
            .collect();
        let any_other_ready = ready
            .iter()
            .any(|a| !signals.team_energy_activators.contains(a));
        let avg_ratio = if non_activator_ratios.is_empty() {
            0.0
        } else {
            non_activator_ratios.iter().sum::<f64>() / (non_activator_ratios.len() as f64)
        };
        let any_near_full = non_activator_ratios.iter().any(|&r| r >= 0.80);
        let delay_activator = any_other_ready || any_near_full || avg_ratio >= 0.65;

        let tier_of = |actor: &str| -> u8 {
            let is_activator = signals.team_energy_activators.contains(actor);
            let is_sustain = is_sustain_or_healer(sim, actor, signals);
            let is_support = is_support_or_debuff_ult(sim, actor, signals);
            let is_memo_owner = signals.memosprite_owners.contains(actor);

            if is_activator {
                if delay_activator {
                    3
                } else {
                    // Allies are low on energy and nothing else is ready: battery immediately.
                    0
                }
            } else if is_support && !is_memo_owner {
                // Pure debuff/vuln/buff supports cast first so memosprite bursts get full coverage.
                0
            } else if is_sustain {
                // Sustain/healer (including Remembrance healers) before main memosprite carry burst.
                1
            } else if is_support {
                // Support-leaning memosprite owner before pure burst memosprite owners.
                1
            } else {
                // Burst / memosprite carry casts under full buff/vuln/heal coverage.
                2
            }
        };

        ready.sort_by_key(|a| tier_of(a));
    }

    fn ally_target_candidates(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        is_ult: bool,
        mut base: Vec<String>,
        signals: &TeamSignals,
    ) -> Vec<String> {
        if base.len() <= 1 {
            return base;
        }
        let is_activator = signals.team_energy_activators.contains(actor);
        let rank = |cand: &str| -> u8 {
            let is_self = cand == actor;
            let is_memo_owner = signals.memosprite_owners.contains(cand);
            let is_sustain = is_sustain_or_healer(sim, cand, signals);
            if !is_self && is_memo_owner && !is_sustain {
                0
            } else if is_ult && is_activator && is_self {
                // Preserve high-priority self-target probe for team-energy-activation ults.
                1
            } else if !is_self && is_memo_owner {
                2
            } else if !is_self && signals.team_energy_activators.contains(cand) {
                3
            } else if is_self && is_memo_owner && !is_sustain {
                3
            } else {
                4
            }
        };
        base.sort_by_key(|cand| rank(cand));
        base
    }

    fn dedup_frontier_key(
        &self,
        node: &BeamNodeView<'_>,
        _metrics: &RolloutMetrics,
        mut base: FrontierKey,
        signals: &TeamSignals,
    ) -> FrontierKey {
        // Case 1: Trivial `NextTurn` hold clone — aggressively deduplicate repeated same-AV
        // `NextTurn` holds so they cannot flood the frontier (critical for Pure Fiction `30326041`).
        if let Some((actor, av_tenths, same_av_streak, total_trivial)) =
            trailing_next_turn_hold_stats(node.decisions)
        {
            if signals.has_infinite_enemy {
                base.dmg_hundreds = 0;
                base.ult_count = 0;
                if same_av_streak >= 2 || total_trivial >= 3 {
                    // Collapse repeated/chained trivial holds at the same 0.1 AV bucket
                    // (including multi-actor same-AV stalls like triple 104.7 AV holds in PF)
                    // into a single slot; `beam.rs` sorts `scored` descending first so the
                    // strongest trajectory always wins.
                    base.av_cents = ((base.av_cents as f64) / 10.0).round() as i64 * 10;
                    base.extra_tag = tag_hash(0x5245_4D31, "*", av_tenths);
                } else {
                    base.extra_tag = tag_hash(0x5245_4D30, actor, 0);
                }
                return base;
            }
            if same_av_streak >= 2 {
                base.dmg_hundreds = 0;
                base.ult_count = 0;
                base.extra_tag = tag_hash(0x5245_4D32, actor, av_tenths);
                return base;
            }
        }

        // Case 2: Non-trivial semantic anchor hold — keep its category isolated from trivial
        // `NextTurn` holds so memosprite/wave/before-owner anchors aren't evicted by hold noise.
        if let Some(last) = node.decisions.last() {
            if last.choice == UltChoice::Hold {
                if let Some(rule) = last.hold_rule.as_ref().filter(|r| r.is_non_trivial()) {
                    let disc = rule.discriminant() as u64;
                    if signals.has_infinite_enemy {
                        base.dmg_hundreds /= 100; // 10k damage buckets
                    }
                    base.extra_tag = 0x5245_4D40_0000_0000 | disc;
                    return base;
                }
            }
        }

        // Case 3: In infinite-enemy (PF) Remembrance runs where `beam.rs` disables the
        // `av_bucket_counts` cap of 2, coarsen damage to 10k buckets so near-twin Cast/Flip
        // nodes don't monopolize all beam slots.
        if signals.has_infinite_enemy {
            base.dmg_hundreds /= 100;
        }
        base
    }

    fn seed_bias(&self, policies: &[(String, String)], signals: &TeamSignals) -> i32 {
        if policies.is_empty() {
            return 0;
        }
        let mut memo_carry_e = false;
        let mut memo_carry_starved = false;
        let mut has_non_memo_support = false;
        let mut non_memo_support_sp_pos = 0i32;
        let mut eaa_count = 0i32;
        let mut e_count = 0i32;

        for (actor, pol) in policies {
            let p = pol.as_str();
            let is_memo_owner = signals.memosprite_owners.contains(actor);
            let is_activator = signals.team_energy_activators.contains(actor);
            let path = signals.actor_paths.get(actor).map(String::as_str).unwrap_or("");
            let is_support_path =
                matches!(path, "abundance" | "preservation" | "harmony" | "nihility");

            if p == "EAA" {
                eaa_count += 1;
            }
            if p == "E" {
                e_count += 1;
            }

            if is_memo_owner && !is_support_path && !is_activator {
                match p {
                    "E" => memo_carry_e = true,
                    "A" => memo_carry_starved = true,
                    _ => {}
                }
            } else if !is_memo_owner && !is_activator && is_support_path {
                has_non_memo_support = true;
                match p {
                    "EAA" | "EA" => non_memo_support_sp_pos += 2,
                    "A" => non_memo_support_sp_pos += 1,
                    _ => {}
                }
            }
        }

        // Never boost rotations that starve memosprite carries on Basic-only.
        if memo_carry_starved && !memo_carry_e {
            return 0;
        }

        // Return a positive bias ONLY for strongly structured SP-funnel seeds (`EAA`/`EA` on
        // non-memosprite supports paired with `E` on carries, or explicit `EAA`+`E` in
        // all-Remembrance teams) so `select_diverse_seeds` Pass 1 preserves distinct-AV diversity
        // instead of letting slight `EA` twins displace strong `EAA`/`E` seeds.
        if has_non_memo_support && memo_carry_e && non_memo_support_sp_pos > 0 {
            return (non_memo_support_sp_pos + 1).clamp(0, 6);
        }
        if signals.memosprite_owners.len() >= 2 && eaa_count >= 1 && e_count >= 2 {
            return 2;
        }
        0
    }

    fn adaptive_sp_bias(&self, sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> i32 {
        // Free or SP-positive skills should almost always be preferred.
        if let Some(ss) = sim.skill_sets.get(actor) {
            if ss.skill_sp_delta >= 0 {
                return 2;
            }
        }

        let sp = sim.world.sp.current_sp;
        let max_sp = sim.world.sp.max_sp;
        let is_activator = signals.team_energy_activators.contains(actor);
        let is_memo_owner = signals.memosprite_owners.contains(actor);
        let is_sustain = is_sustain_or_healer(sim, actor, signals);

        if is_sustain {
            let ally_low_hp = sim.world.entities.iter().any(|e| {
                !e.is_enemy
                    && !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_stage_controller
                    && !e.is_departed
                    && e.current_hp > 0.0
                    && e.base_max_hp > 0.0
                    && (e.current_hp / e.base_max_hp) < 0.65
            });
            if ally_low_hp {
                return 2;
            }
            if sp <= 1 {
                return -2;
            }
            if sp >= max_sp.saturating_sub(1) {
                return 1;
            }
            return -1;
        }

        if is_memo_owner {
            if !owner_has_living_memosprite(sim, actor) {
                return 3;
            }
            if sp >= 2 {
                return 2;
            }
            if sp == 1 {
                return 1;
            }
            return 0;
        }

        if is_activator {
            if sp >= 2 {
                return 1;
            }
            if sp == 1 {
                return 0;
            }
            return -1;
        }

        // Non-memosprite support/sub-DPS: prefer Basic when SP is tight, Skill when capped.
        if sp <= 1 {
            -2
        } else if sp >= max_sp {
            1
        } else {
            -1
        }
    }

    fn score_tie_break(
        &self,
        sim: &TurnSimulator,
        _metrics: &RolloutMetrics,
        signals: &TeamSignals,
    ) -> f64 {
        let mut bonus = (sim.world.sp.current_sp as f64) * 0.5;
        let mut living_memos = 0usize;
        for e in &sim.world.entities {
            if is_living_player_memosprite(e) {
                living_memos += 1;
            } else if !e.is_enemy
                && !e.is_countdown
                && !e.is_battle_event
                && !e.is_stage_controller
                && !e.is_departed
                && e.current_hp > 0.0
                && e.max_energy > 0.0
                && (signals.memosprite_owners.contains(&e.name)
                    || signals.team_energy_activators.contains(&e.name))
            {
                bonus += (e.energy / e.max_energy).clamp(0.0, 1.0) * 2.0;
            }
        }
        bonus += living_memos as f64;
        bonus
    }

    fn extra_lns_pairs(&self, sim: &TurnSimulator, signals: &TeamSignals) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
        let mut push_unique = |a: &str, b: &str| {
            if a != b
                && is_living_player_avatar(sim, a)
                && is_living_player_avatar(sim, b)
                && seen.insert((a.to_string(), b.to_string()))
            {
                pairs.push((a.to_string(), b.to_string()));
            }
        };

        let mut carries: Vec<&str> = signals
            .team_actors
            .iter()
            .filter(|a| is_non_sustain_memo_owner(sim, a, signals))
            .map(String::as_str)
            .collect();
        let other_owners: Vec<&str> = signals
            .team_actors
            .iter()
            .filter(|a| signals.memosprite_owners.contains(a.as_str()) && !carries.contains(&a.as_str()))
            .map(String::as_str)
            .collect();
        carries.extend(other_owners);

        // 1. Pair team-energy activators with memosprite carries (both directions).
        for act in &signals.team_actors {
            if !signals.team_energy_activators.contains(act) {
                continue;
            }
            for &carry in &carries {
                push_unique(act, carry);
            }
            for &carry in &carries {
                push_unique(carry, act);
            }
        }

        // 2. Pair non-activator supports/healers with memosprite carries.
        for sup in &signals.team_actors {
            if signals.team_energy_activators.contains(sup) {
                continue;
            }
            let is_sup = is_sustain_or_healer(sim, sup, signals)
                || is_support_or_debuff_ult(sim, sup, signals);
            if !is_sup {
                continue;
            }
            for &carry in &carries {
                if is_non_sustain_memo_owner(sim, carry, signals) {
                    push_unique(sup, carry);
                }
            }
        }

        pairs.truncate(8);
        pairs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsr_kernel::entity::{Entity, EntityId};
    use hsr_kernel::simulator::ActorSkillSet;
    use rustc_hash::FxHashMap;
    use std::collections::BTreeMap;

    fn make_avatar(
        id: u32,
        name: &str,
        path: &str,
        speed: f64,
        dist: f64,
        energy: f64,
        max_energy: f64,
    ) -> Entity {
        let mut e = Entity::new(EntityId(id), name, speed, 1000.0, false);
        e.avatar_base_type = path.to_string();
        e.distance_remaining = dist;
        e.energy = energy;
        e.max_energy = max_energy;
        e.current_hp = 1000.0;
        e.base_max_hp = 1000.0;
        e
    }

    fn make_memosprite(id: u32, name: &str, master: &str, speed: f64, dist: f64) -> Entity {
        let mut e = Entity::new(EntityId(id), name, speed, 500.0, false);
        e.is_memosprite = true;
        e.master_name = Some(master.to_string());
        e.distance_remaining = dist;
        e.current_hp = 500.0;
        e.base_max_hp = 500.0;
        e
    }

    fn make_metrics(av: f64, dmg: f64, ult_count: usize) -> RolloutMetrics {
        RolloutMetrics {
            policies: Vec::new(),
            victory: true,
            defeat: false,
            final_av: av,
            final_cycle: 0,
            final_wave: 1,
            wave_clear_avs: vec![47.87],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 10,
            total_actions: 10,
            ult_count,
            player_damage: dmg,
            player_hits: 20,
            total_damage: dmg,
            dpav100: dmg / av.max(1.0) * 100.0,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        }
    }

    fn build_fixture() -> (TurnSimulator, TeamSignals) {
        let mut sim = TurnSimulator::new();
        let carry = make_avatar(1, "CarryMemo", "Remembrance", 130.0, 4000.0, 90.0, 120.0);
        let mut healer = make_avatar(2, "HealerMemo", "Remembrance", 160.0, 2000.0, 40.0, 140.0);
        healer.base_outgoing_healing = 0.35;
        let support = make_avatar(3, "Buffer", "Harmony", 140.0, 3000.0, 100.0, 120.0);
        let activator = make_avatar(4, "Activator", "Remembrance", 150.0, 6000.0, 240.0, 240.0);
        let memo = make_memosprite(5, "SpriteA", "CarryMemo", 120.0, 1000.0);
        let enemy = Entity::new(EntityId(101), "Enemy1", 100.0, 10_000.0, true);
        for e in [carry, healer, support, activator, memo, enemy] {
            sim.world.add_entity(e);
        }
        sim.world.sp.set_max_sp(5);
        sim.world.sp.current_sp = 2;

        let mut ss_carry = ActorSkillSet::ally("b", "s", "u");
        ss_carry.skill_sp_delta = -1;
        sim.skill_sets.insert("CarryMemo".to_string(), ss_carry);
        let mut ss_healer = ActorSkillSet::ally("b", "s", "u");
        ss_healer.skill_sp_delta = -1;
        sim.skill_sets.insert("HealerMemo".to_string(), ss_healer);
        let mut ss_sup = ActorSkillSet::ally("b", "s", "u");
        ss_sup.skill_sp_delta = 0;
        sim.skill_sets.insert("Buffer".to_string(), ss_sup);
        let mut ss_act = ActorSkillSet::ally("b", "s", "u");
        ss_act.skill_sp_delta = -1;
        sim.skill_sets.insert("Activator".to_string(), ss_act);

        let mut actor_paths = FxHashMap::default();
        actor_paths.insert("CarryMemo".to_string(), "remembrance".to_string());
        actor_paths.insert("HealerMemo".to_string(), "remembrance".to_string());
        actor_paths.insert("Buffer".to_string(), "harmony".to_string());
        actor_paths.insert("Activator".to_string(), "remembrance".to_string());

        let signals = TeamSignals {
            team_actors: vec![
                "CarryMemo".to_string(),
                "HealerMemo".to_string(),
                "Buffer".to_string(),
                "Activator".to_string(),
            ],
            actor_paths,
            memosprite_owners: ["CarryMemo", "HealerMemo", "Activator"]
                .into_iter()
                .map(String::from)
                .collect(),
            has_memosprites: true,
            team_energy_activators: ["Activator"].into_iter().map(String::from).collect(),
            friend_select_ult_actors: ["Buffer", "Activator"]
                .into_iter()
                .map(String::from)
                .collect(),
            has_infinite_enemy: true,
            ..Default::default()
        };
        (sim, signals)
    }

    #[test]
    fn priority_hold_rules_emit_memo_anchor_and_activator_delay() {
        let (mut sim, signals) = build_fixture();
        let prof = RemembranceProfile;
        let upcoming = vec![
            "HealerMemo".to_string(),
            "Buffer".to_string(),
            "CarryMemo".to_string(),
        ];

        // 1. With a living memosprite, Activator emits `UntilAfterMemospriteTurn` (hard-capped at 1).
        let act_rules = prof.priority_hold_rules(&sim, "Activator", &upcoming, &signals);
        assert_eq!(act_rules.len(), 1);
        assert!(matches!(
            &act_rules[0].0,
            HoldRule::UntilAfterMemospriteTurn {
                target_memosprite: Some(m),
                ..
            } if m == "SpriteA"
        ));

        // 2. Pure non-memosprite support emits `UntilBeforeActorTurn` for `CarryMemo` beyond upcoming[0].
        let sup_rules = prof.priority_hold_rules(&sim, "Buffer", &upcoming, &signals);
        assert_eq!(sup_rules.len(), 1);
        assert!(matches!(
            &sup_rules[0].0,
            HoldRule::UntilBeforeActorTurn { target_actor, .. } if target_actor == "CarryMemo"
        ));

        // 3. With no living memosprite and near-full upcoming[0], Activator delays `UntilAfterActorTurn(2)`.
        sim.world.get_entity_mut("SpriteA").unwrap().current_hp = 0.0;
        sim.world.get_entity_mut("HealerMemo").unwrap().energy = 120.0;
        let act_rules_no_memo = prof.priority_hold_rules(&sim, "Activator", &upcoming, &signals);
        assert_eq!(act_rules_no_memo.len(), 1);
        assert!(matches!(
            (&act_rules_no_memo[0].0, act_rules_no_memo[0].1.as_deref()),
            (
                HoldRule::UntilAfterActorTurn {
                    target_actor,
                    remaining_target_turns: 2,
                    ..
                },
                Some("CarryMemo")
            ) if target_actor == "HealerMemo"
        ));
    }

    #[test]
    fn order_ready_ults_puts_buff_before_burst_and_delays_activator() {
        let (mut sim, signals) = build_fixture();
        let prof = RemembranceProfile;
        let mut ready = vec![
            "Activator".to_string(),
            "CarryMemo".to_string(),
            "HealerMemo".to_string(),
            "Buffer".to_string(),
        ];
        prof.order_ready_ults(&sim, &mut ready, &signals);
        assert_eq!(ready[0], "Buffer");
        assert_eq!(ready[3], "Activator");

        // When only activator is ready and allies are low energy, activator stays first.
        sim.world.get_entity_mut("CarryMemo").unwrap().energy = 20.0;
        sim.world.get_entity_mut("HealerMemo").unwrap().energy = 20.0;
        sim.world.get_entity_mut("Buffer").unwrap().energy = 10.0;
        let mut ready2 = vec!["Activator".to_string(), "CarryMemo".to_string()];
        prof.order_ready_ults(&sim, &mut ready2, &signals);
        // Another ally (`CarryMemo`) is also ready, so activator is still delayed behind it.
        assert_eq!(ready2[0], "CarryMemo");
        assert_eq!(ready2[1], "Activator");
    }

    #[test]
    fn dedup_frontier_key_collapses_repeated_same_av_next_turn_holds() {
        let (sim, signals) = build_fixture();
        let prof = RemembranceProfile;
        let hold_once = vec![UltDecision {
            actor: "Buffer".to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::NextTurn),
            target: None,
            av: 94.0,
            wave: 2,
            turn_seq: 5,
        }];
        let mut hold_twice = hold_once.clone();
        hold_twice.push(UltDecision {
            actor: "Buffer".to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::NextTurn),
            target: None,
            av: 94.0,
            wave: 2,
            turn_seq: 5,
        });
        let mut hold_thrice = hold_twice.clone();
        hold_thrice.push(UltDecision {
            actor: "Buffer".to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::NextTurn),
            target: None,
            av: 94.02,
            wave: 2,
            turn_seq: 5,
        });

        let base_a = FrontierKey {
            victory: true,
            av_cents: 27468,
            w1_bucket: 479,
            dmg_hundreds: 1_000_000,
            ult_count: 19,
            extra_tag: 0,
        };
        let base_b = FrontierKey {
            victory: true,
            av_cents: 27471, // same 0.1 AV bucket
            w1_bucket: 479,
            dmg_hundreds: 1_004_500,
            ult_count: 21,
            extra_tag: 0,
        };
        let m_a = make_metrics(274.68, 100_000_000.0, 19);
        let m_b = make_metrics(274.71, 100_450_000.0, 21);

        let k2 = prof.dedup_frontier_key(
            &BeamNodeView {
                sim: &sim,
                decisions: &hold_twice,
                turn_flips: &[],
                last_was_hold: true,
                last_was_turn_flip: false,
                turns_taken: 8,
                player_turn_idx: 4,
            },
            &m_a,
            base_a,
            &signals,
        );
        let k3 = prof.dedup_frontier_key(
            &BeamNodeView {
                sim: &sim,
                decisions: &hold_thrice,
                turn_flips: &[],
                last_was_hold: true,
                last_was_turn_flip: false,
                turns_taken: 8,
                player_turn_idx: 4,
            },
            &m_b,
            base_b,
            &signals,
        );
        assert_eq!(k2, k3, "repeated same-AV NextTurn holds must collapse");

        // Non-trivial anchor hold stays distinct from trivial NextTurn hold.
        let anchor_hold = vec![UltDecision {
            actor: "Buffer".to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::UntilAfterMemospriteTurn {
                target_memosprite: Some("SpriteA".to_string()),
                remaining_player_turns: 5,
            }),
            target: None,
            av: 94.0,
            wave: 2,
            turn_seq: 5,
        }];
        let k_anchor = prof.dedup_frontier_key(
            &BeamNodeView {
                sim: &sim,
                decisions: &anchor_hold,
                turn_flips: &[],
                last_was_hold: true,
                last_was_turn_flip: false,
                turns_taken: 8,
                player_turn_idx: 4,
            },
            &m_a,
            base_a,
            &signals,
        );
        assert_ne!(k2, k_anchor);
    }

    #[test]
    fn ally_targets_and_lns_pairs_prioritize_memo_carry_and_activator() {
        let (sim, signals) = build_fixture();
        let prof = RemembranceProfile;

        let reordered = prof.ally_target_candidates(
            &sim,
            "Activator",
            true,
            vec![
                "HealerMemo".to_string(),
                "Buffer".to_string(),
                "Activator".to_string(),
                "CarryMemo".to_string(),
            ],
            &signals,
        );
        assert_eq!(reordered[0], "CarryMemo");
        assert_eq!(reordered[1], "Activator");
        assert_eq!(reordered[2], "HealerMemo");
        assert_eq!(reordered[3], "Buffer");

        let pairs = prof.extra_lns_pairs(&sim, &signals);
        assert!(pairs.contains(&("Activator".to_string(), "CarryMemo".to_string())));
        assert!(pairs.contains(&("CarryMemo".to_string(), "Activator".to_string())));
        assert!(pairs.contains(&("Buffer".to_string(), "CarryMemo".to_string())));
    }

    #[test]
    fn seed_bias_adaptive_sp_and_tie_break() {
        let (mut sim, signals) = build_fixture();
        let prof = RemembranceProfile;

        let balanced = vec![
            ("CarryMemo".to_string(), "E".to_string()),
            ("HealerMemo".to_string(), "EAA".to_string()),
            ("Buffer".to_string(), "EA".to_string()),
            ("Activator".to_string(), "E".to_string()),
        ];
        let starved = vec![
            ("CarryMemo".to_string(), "A".to_string()),
            ("HealerMemo".to_string(), "E".to_string()),
            ("Buffer".to_string(), "E".to_string()),
            ("Activator".to_string(), "E".to_string()),
        ];
        assert!(prof.seed_bias(&balanced, &signals) > prof.seed_bias(&starved, &signals));

        // Free skill (`skill_sp_delta == 0`) always prefers Skill.
        assert_eq!(prof.adaptive_sp_bias(&sim, "Buffer", &signals), 2);
        // CarryMemo with living memosprite and SP=2 prefers Skill.
        assert_eq!(prof.adaptive_sp_bias(&sim, "CarryMemo", &signals), 2);
        // HealerMemo with SP=1 and healthy team prefers Basic.
        sim.world.sp.current_sp = 1;
        assert_eq!(prof.adaptive_sp_bias(&sim, "HealerMemo", &signals), -2);
        // HealerMemo with injured ally prefers Skill even at low SP.
        sim.world.get_entity_mut("CarryMemo").unwrap().current_hp = 400.0;
        assert_eq!(prof.adaptive_sp_bias(&sim, "HealerMemo", &signals), 2);
        // Activator without living memosprite prefers Skill to summon.
        assert_eq!(prof.adaptive_sp_bias(&sim, "Activator", &signals), 3);

        let m = make_metrics(140.0, 50_000_000.0, 10);
        let b1 = prof.score_tie_break(&sim, &m, &signals);
        sim.world.sp.current_sp = 4;
        let b2 = prof.score_tie_break(&sim, &m, &signals);
        assert!(b2 > b1);
    }

    #[test]
    fn inspect_ability_role_follows_phase01_to_phase02_heal() {
        use hsr_kernel::vm::ir::AbilityDef;
        use std::sync::Arc;

        let (mut sim, signals) = build_fixture();
        // Replace CarryMemo's outgoing healing with 0 and register a Phase01->Phase02 HealHP skill
        // on a Remembrance actor to verify Phase02 delegation detection.
        let mut p1 = AbilityDef::default();
        p1.name = "MemoHeal_Skill_Phase01".to_string();
        p1.on_start = Arc::from(vec![serde_json::json!({
            "$type": "RPG.GameCore.TriggerAbility",
            "AbilityName": { "Value": "MemoHeal_Skill_Phase02" }
        })]);
        let mut p2 = AbilityDef::default();
        p2.name = "MemoHeal_Skill_Phase02".to_string();
        p2.on_start = Arc::from(vec![serde_json::json!({
            "$type": "RPG.GameCore.HealHP",
            "HealValue": 100.0
        })]);
        let bundle = Arc::make_mut(&mut sim.world.bundle);
        bundle.abilities.insert(p1.name.clone(), p1);
        bundle.abilities.insert(p2.name.clone(), p2);

        let healer2 = make_avatar(6, "HiddenHealer", "Remembrance", 155.0, 1500.0, 0.0, 120.0);
        sim.world.add_entity(healer2);
        sim.skill_sets.insert(
            "HiddenHealer".to_string(),
            ActorSkillSet::ally("b", "MemoHeal_Skill_Phase01", "u"),
        );
        assert!(is_sustain_or_healer(&sim, "HiddenHealer", &signals));
        assert!(!is_sustain_or_healer(&sim, "CarryMemo", &signals));
    }
}
