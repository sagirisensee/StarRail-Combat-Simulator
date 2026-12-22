//! Elation / Aha (`StartElationTime`) / Punchline archetype solver profile.
//!
//! 100% data- and mechanics-driven (zero hardcoded character names): derives every role,
//! anchor, ordering, SP bias, and frontier discriminator purely from [`TeamSignals`] and
//! live [`TurnSimulator`] state/flags/stats.

use crate::beam::{HoldRule, UltChoice};
use crate::freerun::RolloutMetrics;
use crate::solver::archetype::{
    ArchetypeKind, ArchetypeProfile, BeamNodeView, FrontierKey, TeamSignals,
};
use hsr_kernel::simulator::TurnSimulator;
use hsr_kernel::vm::target_alias::TargetWorld;
use rustc_hash::{FxHashSet, FxHasher};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

pub struct ElationProfile;

const MAX_ELATION_HOLD_RULES_PER_ACTOR: usize = 6;
const ECHO_CAP_NEAR_FULL_RATIO: f64 = 0.85;
const ECHO_HOLD_MIN_RATIO: f64 = 0.15;
const FRONTIER_TARGET_DOMAIN_BIT: u64 = 1 << 63;

fn is_living_ally(sim: &TurnSimulator, actor: &str) -> bool {
    sim.world.get_entity(actor).is_some_and(|e| {
        !e.is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

/// True when `actor` has a continuous multi-press skill sequence registered by the VM
/// (e.g. a repeatable `Skill02 -> Skill21* -> Skill11` SP-hungry Elation engine).
fn is_continuous_skill_actor(sim: &TurnSimulator, actor: &str) -> bool {
    sim.world
        .entity_hold_turn_skills
        .get(actor)
        .is_some_and(|skills| !skills.is_empty())
}

/// Overflow-banked Elation carry exposing a capped shared/echo point pool (`elation_echo_point_max`).
fn is_capped_elation_carry(actor: &str, signals: &TeamSignals) -> bool {
    signals
        .shared_resource_caps
        .get(actor)
        .is_some_and(|&cap| cap > 0.0)
}

/// Current `(value, cap, ratio)` for an actor's capped overflow/echo resource, if any.
fn echo_resource_state(
    sim: &TurnSimulator,
    actor: &str,
    signals: &TeamSignals,
) -> Option<(f64, f64, f64)> {
    let cap = signals
        .shared_resource_caps
        .get(actor)
        .copied()
        .or_else(|| sim.world.get_entity(actor).and_then(|e| e.elation_echo_point_max))?;
    if !cap.is_finite() || cap <= 0.0 {
        return None;
    }
    let cur = sim
        .world
        .entity_property(actor, "ElationEchoPoint")
        .clamp(0.0, cap);
    Some((cur, cap, (cur / cap).clamp(0.0, 1.0)))
}

/// True for Elation carries (capped overflow carries first, otherwise non-`FriendSelect`-Ult
/// Elation avatars).
fn is_elation_carry(actor: &str, signals: &TeamSignals) -> bool {
    is_capped_elation_carry(actor, signals)
        || (signals.elation_actors.contains(actor)
            && !signals.friend_select_ult_actors.contains(actor))
}

/// True for resource batteries that can generate SP for SP-hungry Elation engines without
/// sacrificing continuous multi-press bursts.
fn is_resource_battery(sim: &TurnSimulator, actor: &str, signals: &TeamSignals) -> bool {
    if is_continuous_skill_actor(sim, actor) {
        return false;
    }
    signals.friend_select_ult_actors.contains(actor)
        || signals.friend_select_supports.contains(actor)
        || signals.team_aa_actors.contains(actor)
        || signals.team_energy_activators.contains(actor)
        || (signals.elation_actors.contains(actor) && !is_capped_elation_carry(actor, signals))
}

/// Same-AV Ult priority bucket (lower = cast earlier):
/// 0: `FriendSelect` Ult resource-battery / buff supports
/// 1: Other supports / debuffers / team-AA / team-energy activators
/// 2: Non-capped Elation actors (sub-DPS / Punchline spawners)
/// 3: Capped overflow-banked Elation carries (burst last to inherit buffs & overflow)
fn ult_order_tier(actor: &str, signals: &TeamSignals) -> u8 {
    if signals.friend_select_ult_actors.contains(actor) {
        0
    } else if !is_capped_elation_carry(actor, signals)
        && (signals.team_aa_actors.contains(actor)
            || signals.team_energy_activators.contains(actor)
            || !signals.elation_actors.contains(actor))
    {
        1
    } else if !is_capped_elation_carry(actor, signals) {
        2
    } else {
        3
    }
}

fn push_unique_rule(
    out: &mut Vec<(HoldRule, Option<String>)>,
    item: (HoldRule, Option<String>),
) {
    if out.len() < MAX_ELATION_HOLD_RULES_PER_ACTOR && !out.contains(&item) {
        out.push(item);
    }
}

/// Returns living non-`exclude` allies ordered as Elation carries first (capped carries sorted
/// by echo ratio / base elation), then other Elation actors, then remaining allies.
fn ranked_elation_allies(
    sim: &TurnSimulator,
    exclude: &str,
    candidates: &[String],
    is_ult: bool,
    signals: &TeamSignals,
) -> Vec<String> {
    let mut scored: Vec<((u8, i64, i64, usize), String)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() != exclude)
        .map(|(orig_idx, ally)| {
            let e = sim.world.get_entity(ally);
            let is_capped = is_capped_elation_carry(ally, signals);
            let is_elation = signals.elation_actors.contains(ally);
            let is_cont = is_continuous_skill_actor(sim, ally);
            let energy_short = e.is_some_and(|ent| ent.max_energy > 0.0 && ent.energy + 1e-3 < ent.max_energy);
            let echo_pct = echo_resource_state(sim, ally, signals)
                .map(|(_, _, r)| (r * 1000.0).round() as i64)
                .unwrap_or(0);
            let base_elation_pct = e
                .map(|ent| (ent.base_elation * 1000.0).round() as i64)
                .unwrap_or(0);

            let tier = if is_capped {
                0
            } else if !is_ult && is_cont {
                1
            } else if is_ult && is_elation && energy_short {
                1
            } else if is_elation {
                2
            } else {
                3
            };
            let secondary = if is_ult {
                // On Ults, prefer energy-hungry Elation teammates slightly when echo ratio ties.
                -(echo_pct + if energy_short { 100 } else { 0 })
            } else {
                -echo_pct
            };
            ((tier, secondary, -base_elation_pct, orig_idx), ally.clone())
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out: Vec<String> = scored.into_iter().map(|(_, n)| n).collect();
    // Preserve self if it was explicitly present in `candidates` (never drop legal targets).
    if candidates.iter().any(|a| a == exclude) {
        out.push(exclude.to_string());
    }
    out
}

/// Active non-halo `Endurance` modifier on `target` (captures Elation overflow/enhanced states
/// whose names do not necessarily end in `_Ultra`).
fn active_endurance_modifier(sim: &TurnSimulator, target: &str) -> Option<u64> {
    let uids = sim.world.modifier_engine.owner_modifier_uids_slice(target, None);
    if uids.is_empty() {
        return None;
    }
    for &uid in uids {
        if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
            if m.behavior_flags.contains("Endurance") && !m.is_halo && !m.name.ends_with("_Ultra") {
                return Some(uid);
            }
        }
    }
    None
}

impl ArchetypeProfile for ElationProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Elation
    }

    fn priority_hold_rules(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        upcoming: &[String],
        signals: &TeamSignals,
    ) -> Vec<(HoldRule, Option<String>)> {
        let mut out = Vec::new();
        if !signals.has_elation_time {
            return out;
        }

        let in_elation = sim.world.in_elation_time;
        let is_fs_ult = signals.friend_select_ult_actors.contains(actor);
        let is_capped = is_capped_elation_carry(actor, signals);
        let is_carry = is_elation_carry(actor, signals);
        let echo_state = echo_resource_state(sim, actor, signals);

        // 1. Anchor `UntilAfterElationTime` when an Aha / Elation Time window is active or
        //    shared Punchline resources are primed, so post-Aha refund/overflow Ults align cleanly.
        let elation_primed = in_elation
            || sim.world.elation_points >= 1.0
            || echo_state.is_some_and(|(_, _, r)| r >= ECHO_HOLD_MIN_RATIO);
        if elation_primed && (in_elation || is_carry || is_fs_ult || signals.elation_actors.contains(actor)) {
            // Keep `pending_ult_target` unbound (`None`) so Beam/Refine can freely pair any target on release.
            push_unique_rule(
                &mut out,
                (
                    HoldRule::UntilAfterElationTime {
                        saw_elation_time: in_elation,
                        remaining_player_turns: if in_elation { 6 } else { 8 },
                    },
                    None,
                ),
            );
        }

        // 2. Threshold/overflow-aware hold for capped Elation carries: if echo/overflow pool is
        //    partially filled but below cap, test holding until the next upcoming resource battery
        //    or Elation teammate acts (allowing overflow absorption before casting Ult).
        if is_capped {
            if let Some((cur, cap, ratio)) = echo_state {
                if cur > 0.0 && cur + 1e-3 < cap && ratio < ECHO_CAP_NEAR_FULL_RATIO {
                    if let Some(feeder) = upcoming.iter().find(|ally| {
                        ally.as_str() != actor
                            && is_living_ally(sim, ally)
                            && (signals.friend_select_ult_actors.contains(ally.as_str())
                                || signals.friend_select_supports.contains(ally.as_str())
                                || signals.elation_actors.contains(ally.as_str()))
                    }) {
                        push_unique_rule(
                            &mut out,
                            (
                                HoldRule::UntilAfterActorTurn {
                                    target_actor: feeder.clone(),
                                    remaining_target_turns: 1,
                                    remaining_player_turns: 5,
                                },
                                None,
                            ),
                        );
                    }
                }
            }
        }

        // 3. `FriendSelect` paired Ult holds: ensure supports explicitly explore holding for
        //    (a) capped Elation carries and non-`FriendSelect` Elation teammates beyond `upcoming[0..2]`
        //    (bound to that ally), and (b) non-`_Ultra` Endurance states on Elation carries.
        if is_fs_ult {
            let mut paired_targets: Vec<String> = Vec::new();
            for name in &signals.team_actors {
                if name == actor || !is_living_ally(sim, name) {
                    continue;
                }
                if is_capped_elation_carry(name, signals) || signals.elation_actors.contains(name) {
                    paired_targets.push(name.clone());
                }
            }
            let ranked = ranked_elation_allies(sim, actor, &paired_targets, true, signals);
            let upcoming_head: FxHashSet<&str> =
                upcoming.iter().take(2).map(String::as_str).collect();
            for ally in ranked {
                if !upcoming_head.contains(ally.as_str()) {
                    push_unique_rule(
                        &mut out,
                        (
                            HoldRule::UntilAfterActorTurn {
                                target_actor: ally.clone(),
                                remaining_target_turns: 1,
                                remaining_player_turns: 6,
                            },
                            Some(ally.clone()),
                        ),
                    );
                }
                if let Some(mod_uid) = active_endurance_modifier(sim, &ally) {
                    push_unique_rule(
                        &mut out,
                        (
                            HoldRule::UntilStateEnd {
                                target_actor: ally.clone(),
                                modifier_uid: mod_uid,
                                remaining_player_turns: 16,
                            },
                            Some(ally),
                        ),
                    );
                }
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
        ready.sort_by(|a, b| {
            let ta = ult_order_tier(a, signals);
            let tb = ult_order_tier(b, signals);
            ta.cmp(&tb)
                .then_with(|| {
                    // Within the same tier, prefer lower energy-overflow actors first, then
                    // higher base elation supports / deterministic name order.
                    let ea = sim
                        .world
                        .get_entity(a)
                        .map(|e| e.energy - e.max_energy)
                        .unwrap_or(0.0);
                    let eb = sim
                        .world
                        .get_entity(b)
                        .map(|e| e.energy - e.max_energy)
                        .unwrap_or(0.0);
                    eb.partial_cmp(&ea).unwrap_or(Ordering::Equal)
                })
                .then_with(|| a.cmp(b))
        });
    }

    fn seed_bias(&self, policies: &[(String, String)], signals: &TeamSignals) -> i32 {
        if !signals.has_elation_time || policies.is_empty() {
            return 0;
        }
        let mut bias = 0i32;
        let mut has_sp_positive_non_capped = false;
        let mut has_sp_hungry_engine_e = false;
        let mut all_e = true;

        for (actor, pol) in policies {
            let is_sp_pos = matches!(pol.as_str(), "A" | "EA" | "EAA" | "AEA");
            let is_full_e = pol == "E";
            if !is_full_e {
                all_e = false;
            }
            if is_capped_elation_carry(actor, signals) {
                // Overflow-capped carries often run enhanced-basic / SP-positive cycles (`A`/`EA`/`EAA`).
                if is_sp_pos {
                    bias += 2;
                }
            } else if signals.friend_select_ult_actors.contains(actor) {
                // Keep both Skill-spam and SP-positive `FriendSelect` supports competitive as seeds.
                if matches!(pol.as_str(), "E" | "EA" | "EAA" | "A") {
                    bias += 1;
                }
                if is_sp_pos {
                    has_sp_positive_non_capped = true;
                }
            } else if signals.elation_actors.contains(actor) {
                if is_full_e {
                    has_sp_hungry_engine_e = true;
                    bias += 1;
                } else if is_sp_pos {
                    has_sp_positive_non_capped = true;
                    bias += 2;
                }
            } else if is_sp_pos {
                has_sp_positive_non_capped = true;
                bias += 1;
            }
        }

        if has_sp_positive_non_capped && has_sp_hungry_engine_e {
            bias += 3;
        }
        if all_e && policies.len() >= 3 {
            bias -= 2;
        }
        bias
    }

    fn is_micro_step(&self, sim: &TurnSimulator, actor: &str, _signals: &TeamSignals) -> bool {
        sim.world.scheduler.continuous_action_hold() && is_continuous_skill_actor(sim, actor)
    }

    fn ally_target_candidates(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        is_ult: bool,
        base: Vec<String>,
        signals: &TeamSignals,
    ) -> Vec<String> {
        if base.len() <= 1 || !signals.has_elation_time {
            return base;
        }
        ranked_elation_allies(sim, actor, &base, is_ult, signals)
    }

    fn dedup_frontier_key(
        &self,
        node: &BeamNodeView<'_>,
        _metrics: &RolloutMetrics,
        mut base: FrontierKey,
        signals: &TeamSignals,
    ) -> FrontierKey {
        if !signals.has_elation_time {
            return base;
        }

        // Preserve distinct `FriendSelect` target choices (both immediate Cast targets and
        // Hold-bound pending targets) so same-AV `NextTurn` clones never crowd them out.
        let mut has_target_choice = false;
        let mut hasher = FxHasher::default();
        for d in node.decisions {
            if let Some(ref tgt) = d.target {
                has_target_choice = true;
                let tag: u8 = match d.choice {
                    UltChoice::Cast => 1,
                    UltChoice::Hold => 2,
                };
                tag.hash(&mut hasher);
                d.actor.hash(&mut hasher);
                tgt.hash(&mut hasher);
                d.wave.hash(&mut hasher);
            }
        }
        if has_target_choice {
            base.extra_tag = FRONTIER_TARGET_DOMAIN_BIT | (hasher.finish() & !FRONTIER_TARGET_DOMAIN_BIT);
            return base;
        }

        // In finite-HP clear races, collapse near-identical untargeted `NextTurn` hold clones
        // at the exact same AV/wave by coarsening `dmg_hundreds` so they don't flood the beam.
        if !signals.has_infinite_enemy
            && node.last_was_hold
            && node.decisions.last().is_some_and(|d| {
                d.choice == UltChoice::Hold
                    && d.target.is_none()
                    && matches!(d.hold_rule, Some(HoldRule::NextTurn) | None)
            })
        {
            base.dmg_hundreds /= 50;
            base.extra_tag = 0;
        }
        base
    }

    fn score_tie_break(
        &self,
        sim: &TurnSimulator,
        _metrics: &RolloutMetrics,
        signals: &TeamSignals,
    ) -> f64 {
        if !signals.has_elation_time {
            return 0.0;
        }
        let mut bonus = 0.0;
        // Shared Punchline headroom.
        bonus += sim.world.elation_points.max(0.0) * 0.01;
        // SP headroom for SP-hungry Elation engines.
        bonus += sim.world.sp.current_sp.max(0) as f64 * 0.1;

        for actor in &signals.team_actors {
            if !is_living_ally(sim, actor) {
                continue;
            }
            if let Some((_, _, ratio)) = echo_resource_state(sim, actor, signals) {
                bonus += ratio * 1.0;
            }
            if is_elation_carry(actor, signals) {
                if let Some(e) = sim.world.get_entity(actor) {
                    if e.max_energy > 0.0 {
                        bonus += (e.energy / e.max_energy).clamp(0.0, 1.0) * 0.5;
                    }
                }
            }
        }
        bonus
    }

    fn adaptive_sp_bias(
        &self,
        sim: &TurnSimulator,
        actor: &str,
        signals: &TeamSignals,
    ) -> i32 {
        if !signals.has_elation_time {
            return 0;
        }
        let sp = sim.world.sp.current_sp;
        let max_sp = sim.world.sp.max_sp;
        let is_cont = is_continuous_skill_actor(sim, actor);

        // Near overflow cap on a capped carry: favor Basic to avoid starving the SP pool.
        if let Some((_, _, ratio)) = echo_resource_state(sim, actor, signals) {
            if ratio >= ECHO_CAP_NEAR_FULL_RATIO {
                return -1;
            }
        }

        // Low SP: bias non-continuous-skill resource batteries toward Basic (A).
        if sp <= 1 && is_resource_battery(sim, actor, signals) {
            return -2;
        }

        // High SP surplus: bias continuous-skill engines or `FriendSelect` Ult supports toward Skill (E).
        if max_sp > 0
            && sp >= max_sp.saturating_sub(1)
            && (is_cont || signals.friend_select_ult_actors.contains(actor))
        {
            return 2;
        }

        0
    }

    fn extra_lns_pairs(
        &self,
        sim: &TurnSimulator,
        signals: &TeamSignals,
    ) -> Vec<(String, String)> {
        if !signals.has_elation_time {
            return Vec::new();
        }
        let mut pairs = Vec::new();
        let mut fs_actors: Vec<String> = signals
            .friend_select_ult_actors
            .iter()
            .filter(|a| is_living_ally(sim, a))
            .cloned()
            .collect();
        fs_actors.sort();

        let mut elation_pool: Vec<String> = signals
            .elation_actors
            .iter()
            .chain(signals.shared_resource_caps.keys())
            .filter(|a| is_living_ally(sim, a))
            .cloned()
            .collect::<FxHashSet<_>>()
            .into_iter()
            .collect();
        // Prioritize capped Elation carries first, then other Elation actors deterministically.
        elation_pool.sort_by(|a, b| {
            let ca = !is_capped_elation_carry(a, signals);
            let cb = !is_capped_elation_carry(b, signals);
            ca.cmp(&cb).then_with(|| a.cmp(b))
        });

        for fs in &fs_actors {
            for target in &elation_pool {
                if fs != target {
                    let pair = (fs.clone(), target.clone());
                    if !pairs.contains(&pair) {
                        pairs.push(pair);
                    }
                }
            }
        }

        // Fallback: if no `FriendSelect` Ult support is alive, pair team-AA / non-capped Elation
        // actors with capped carries.
        if pairs.is_empty() {
            let mut helpers: Vec<String> = signals
                .team_aa_actors
                .iter()
                .chain(signals.elation_actors.iter())
                .filter(|a| is_living_ally(sim, a) && !is_capped_elation_carry(a, signals))
                .cloned()
                .collect::<FxHashSet<_>>()
                .into_iter()
                .collect();
            helpers.sort();
            for h in &helpers {
                for c in elation_pool
                    .iter()
                    .filter(|t| is_capped_elation_carry(t, signals) && t.as_str() != h.as_str())
                {
                    let pair = (h.clone(), c.clone());
                    if !pairs.contains(&pair) {
                        pairs.push(pair);
                    }
                }
            }
        }

        pairs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::beam::{ActionFlip, UltDecision};
    use hsr_kernel::entity::{Entity, EntityId};
    use hsr_kernel::vm::modifier_engine::AddModifierParams;
    use std::collections::BTreeMap;

    fn make_entity(id: u32, name: &str, spd: f64, energy: f64, max_energy: f64) -> Entity {
        let mut e = Entity::new(EntityId(id), name, spd, 3000.0, false);
        e.current_hp = 3000.0;
        e.energy = energy;
        e.max_energy = max_energy;
        e
    }

    fn make_elation_fixture() -> (TurnSimulator, TeamSignals) {
        let mut sim = TurnSimulator::new();

        let mut carry = make_entity(1, "CarryCap", 140.0, 60.0, 60.0);
        carry.elation_echo_point_max = Some(100.0);
        carry.base_elation = 1.2;

        let mut engine = make_entity(2, "EngineCont", 150.0, 120.0, 160.0);
        engine.base_elation = 0.8;

        let mut sub_sup = make_entity(3, "SubSupport", 160.0, 100.0, 180.0);
        sub_sup.base_elation = 0.5;

        let mut fs_sup = make_entity(4, "FsSupport", 155.0, 180.0, 180.0);
        fs_sup.base_elation = 0.4;

        sim.world.entities = vec![carry, engine, sub_sup, fs_sup];
        sim.world.entity_hold_turn_skills.insert(
            "EngineCont".to_string(),
            ["Skill21".to_string()].into_iter().collect(),
        );
        sim.world.sp.current_sp = 3;
        sim.world.sp.max_sp = 8;

        let mut signals = TeamSignals::default();
        signals.team_actors = vec![
            "CarryCap".to_string(),
            "EngineCont".to_string(),
            "SubSupport".to_string(),
            "FsSupport".to_string(),
        ];
        signals.has_elation_time = true;
        signals.elation_actors.insert("CarryCap".to_string());
        signals.elation_actors.insert("EngineCont".to_string());
        signals.elation_actors.insert("SubSupport".to_string());
        signals.elation_actors.insert("FsSupport".to_string());
        signals
            .shared_resource_caps
            .insert("CarryCap".to_string(), 100.0);
        signals
            .friend_select_supports
            .insert("FsSupport".to_string());
        signals
            .friend_select_ult_actors
            .insert("FsSupport".to_string());

        (sim, signals)
    }

    fn make_metrics(victory: bool, av: f64, dmg: f64, ults: usize) -> RolloutMetrics {
        RolloutMetrics {
            policies: Vec::new(),
            victory,
            defeat: false,
            final_av: av,
            final_cycle: 0,
            final_wave: 2,
            wave_clear_avs: vec![67.0, av],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 10,
            total_actions: 10,
            ult_count: ults,
            player_damage: dmg,
            player_hits: 10,
            total_damage: dmg,
            dpav100: if av > 0.0 { dmg / av * 100.0 } else { 0.0 },
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        }
    }

    fn set_echo_points(sim: &mut TurnSimulator, owner: &str, value: f64) {
        let out = sim.world.modifier_engine.add_modifier(
            &sim.world.bundle,
            AddModifierParams {
                owner_id: owner,
                caster_id: owner,
                mod_name: "Test_Echo",
                ability_name: "TestAbility",
                ..Default::default()
            },
            |_| 0.0,
        );
        if let Some(o) = out {
            sim.world
                .modifier_engine
                .stack_property(o.uid, "ElationEchoPoint", value, false, true);
        }
    }

    #[test]
    fn test_order_ready_ults_support_before_carry() {
        let profile = ElationProfile;
        let (sim, signals) = make_elation_fixture();
        let mut ready = vec![
            "CarryCap".to_string(),
            "EngineCont".to_string(),
            "SubSupport".to_string(),
            "FsSupport".to_string(),
        ];
        profile.order_ready_ults(&sim, &mut ready, &signals);
        assert_eq!(ready[0], "FsSupport");
        assert_eq!(ready.last().map(String::as_str), Some("CarryCap"));
    }

    #[test]
    fn test_priority_hold_rules_elation_time_and_friend_select() {
        let profile = ElationProfile;
        let (mut sim, signals) = make_elation_fixture();
        sim.world.in_elation_time = true;
        sim.world.elation_points = 25.0;
        let upcoming = vec!["EngineCont".to_string(), "SubSupport".to_string()];

        let fs_rules = profile.priority_hold_rules(&sim, "FsSupport", &upcoming, &signals);
        assert!(fs_rules.iter().any(|(r, _)| matches!(
            r,
            HoldRule::UntilAfterElationTime {
                saw_elation_time: true,
                ..
            }
        )));
        // `CarryCap` is not in `upcoming[0..2]`, so `FsSupport` gets a paired bound hold for it.
        assert!(fs_rules.iter().any(|(r, t)| matches!(
            r,
            HoldRule::UntilAfterActorTurn { target_actor, .. } if target_actor == "CarryCap"
        ) && t.as_deref() == Some("CarryCap")));

        // Partial echo pool on capped carry triggers overflow-aware hold for an upcoming feeder.
        set_echo_points(&mut sim, "CarryCap", 40.0);
        let carry_rules = profile.priority_hold_rules(&sim, "CarryCap", &upcoming, &signals);
        assert!(carry_rules.iter().any(|(r, _)| matches!(
            r,
            HoldRule::UntilAfterElationTime {
                saw_elation_time: true,
                ..
            }
        )));
        assert!(carry_rules.iter().any(|(r, _)| matches!(
            r,
            HoldRule::UntilAfterActorTurn { target_actor, .. } if target_actor == "EngineCont"
        )));
    }

    #[test]
    fn test_is_micro_step_respects_continuous_hold_and_skill_registry() {
        let profile = ElationProfile;
        let (mut sim, signals) = make_elation_fixture();

        assert!(!profile.is_micro_step(&sim, "EngineCont", &signals));
        sim.world.scheduler.acquire_continuous_action_hold();
        assert!(profile.is_micro_step(&sim, "EngineCont", &signals));
        assert!(!profile.is_micro_step(&sim, "SubSupport", &signals));
        sim.world.scheduler.release_continuous_action_hold();
        assert!(!profile.is_micro_step(&sim, "EngineCont", &signals));
    }

    #[test]
    fn test_dedup_frontier_key_preserves_friend_select_and_collapses_next_turn() {
        let profile = ElationProfile;
        let (sim, mut signals) = make_elation_fixture();
        let m = make_metrics(true, 187.05, 50_000_000.0, 10);
        let base = FrontierKey {
            victory: true,
            av_cents: 18705,
            w1_bucket: 670,
            dmg_hundreds: 500_000,
            ult_count: 10,
            extra_tag: 0,
        };

        let dec_a = vec![UltDecision {
            actor: "FsSupport".to_string(),
            choice: UltChoice::Cast,
            hold_rule: None,
            target: Some("CarryCap".to_string()),
            av: 67.0,
            wave: 1,
            turn_seq: 5,
        }];
        let dec_b = vec![UltDecision {
            actor: "FsSupport".to_string(),
            choice: UltChoice::Cast,
            hold_rule: None,
            target: Some("SubSupport".to_string()),
            av: 67.0,
            wave: 1,
            turn_seq: 5,
        }];
        let flips: Vec<ActionFlip> = Vec::new();
        let view_a = BeamNodeView {
            sim: &sim,
            decisions: &dec_a,
            turn_flips: &flips,
            last_was_hold: false,
            last_was_turn_flip: false,
            turns_taken: 5,
            player_turn_idx: 3,
        };
        let view_b = BeamNodeView {
            sim: &sim,
            decisions: &dec_b,
            turn_flips: &flips,
            last_was_hold: false,
            last_was_turn_flip: false,
            turns_taken: 5,
            player_turn_idx: 3,
        };
        let ka = profile.dedup_frontier_key(&view_a, &m, base, &signals);
        let kb = profile.dedup_frontier_key(&view_b, &m, base, &signals);
        assert_ne!(ka, kb, "distinct FriendSelect targets must not collide");

        let hold_next_1 = vec![UltDecision {
            actor: "EngineCont".to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::NextTurn),
            target: None,
            av: 67.0,
            wave: 1,
            turn_seq: 5,
        }];
        let view_h1 = BeamNodeView {
            sim: &sim,
            decisions: &hold_next_1,
            turn_flips: &flips,
            last_was_hold: true,
            last_was_turn_flip: false,
            turns_taken: 5,
            player_turn_idx: 3,
        };
        let mut base2 = base;
        base2.dmg_hundreds += 12;
        let kh1 = profile.dedup_frontier_key(&view_h1, &m, base, &signals);
        let kh2 = profile.dedup_frontier_key(&view_h1, &m, base2, &signals);
        assert_eq!(kh1, kh2, "untargeted NextTurn holds should collapse nearby dmg");

        // In infinite-HP (PF) mode, do NOT coarsen `dmg_hundreds`.
        signals.has_infinite_enemy = true;
        let kp1 = profile.dedup_frontier_key(&view_h1, &m, base, &signals);
        let kp2 = profile.dedup_frontier_key(&view_h1, &m, base2, &signals);
        assert_ne!(kp1, kp2);
    }

    #[test]
    fn test_extra_lns_pairs_and_ally_candidates() {
        let profile = ElationProfile;
        let (sim, signals) = make_elation_fixture();
        let pairs = profile.extra_lns_pairs(&sim, &signals);
        assert_eq!(pairs[0], ("FsSupport".to_string(), "CarryCap".to_string()));
        assert!(pairs.contains(&("FsSupport".to_string(), "EngineCont".to_string())));
        assert!(pairs.contains(&("FsSupport".to_string(), "SubSupport".to_string())));

        let cands = vec![
            "SubSupport".to_string(),
            "EngineCont".to_string(),
            "CarryCap".to_string(),
        ];
        let ordered = profile.ally_target_candidates(&sim, "FsSupport", true, cands, &signals);
        assert_eq!(ordered[0], "CarryCap");
        assert_eq!(ordered.len(), 3);
    }

    #[test]
    fn test_seed_bias_adaptive_sp_bias_and_tie_break() {
        let profile = ElationProfile;
        let (mut sim, signals) = make_elation_fixture();

        let balanced = vec![
            ("CarryCap".to_string(), "A".to_string()),
            ("EngineCont".to_string(), "E".to_string()),
            ("SubSupport".to_string(), "A".to_string()),
            ("FsSupport".to_string(), "E".to_string()),
        ];
        let all_e = vec![
            ("CarryCap".to_string(), "E".to_string()),
            ("EngineCont".to_string(), "E".to_string()),
            ("SubSupport".to_string(), "E".to_string()),
            ("FsSupport".to_string(), "E".to_string()),
        ];
        assert!(
            profile.seed_bias(&balanced, &signals) > profile.seed_bias(&all_e, &signals),
            "SP-positive battery + E engine should outrank all-E starvation"
        );

        sim.world.sp.current_sp = 0;
        assert!(profile.adaptive_sp_bias(&sim, "SubSupport", &signals) < 0);
        assert_eq!(profile.adaptive_sp_bias(&sim, "EngineCont", &signals), 0);

        sim.world.sp.current_sp = 8;
        assert!(profile.adaptive_sp_bias(&sim, "EngineCont", &signals) > 0);
        assert!(profile.adaptive_sp_bias(&sim, "FsSupport", &signals) > 0);

        let m = make_metrics(true, 100.0, 50_000_000.0, 8);
        let t_low = profile.score_tie_break(&sim, &m, &signals);
        set_echo_points(&mut sim, "CarryCap", 90.0);
        sim.world.elation_points = 30.0;
        let t_high = profile.score_tie_break(&sim, &m, &signals);
        assert!(t_high > t_low);
        assert!(profile.adaptive_sp_bias(&sim, "CarryCap", &signals) < 0);
    }
}
