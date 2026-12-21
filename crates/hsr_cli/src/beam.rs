//! State-cloning Joint Decision Beam Search for Ultimate timing + per-turn E/A optimization.
//!
//! Unlike brittle `(wave, action_index)` delay anchors that can permanently deadlock
//! when hit-energy or turn order shifts by 1 action, this module branches directly on
//! live `TurnSimulator::clone()` states at every decision window:
//! - Ultimate-ready windows:
//!   - `Cast`: fire any ready ally's Ultimate immediately (including `FriendSelect` target choices);
//!   - `Hold`: defer a ready ally's Ultimate (or all ready allies when 2+ are ready simultaneously)
//!     until at least the next turn executes — mathematically deadlock-free.
//! - Controllable player turns (when both `Skill` and `Basic` are legal):
//!   - Branch on `Skill (E)` vs `Basic (A)` jointly with Ultimate timing so multi-step SP / energy /
//!     buff synergies are discovered in a single search tree.
//!
//! Frontier pruning evaluates each candidate node via a parallel fast rollout
//! (`auto_ult = true` to battle end), which gives exact end-of-battle lookahead and
//! guarantees the returned trajectory is never worse than the `auto_ult = true` baseline.

use crate::freerun::{collect_metrics, compare_rollouts_desc, RolloutMetrics, AV_TIE_EPS};
use crate::solver::archetype::{BeamNodeView, CompositeProfile, FrontierKey};
use hsr_kernel::priority_table::ActionKind;
use hsr_kernel::simulator::{BattleSummary, TurnSimulator};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UltChoice {
    Cast,
    Hold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldRule {
    /// Hold until the next turn executes (1-step hold).
    NextTurn,
    /// Hold until `target_actor` is about to take their turn, or `remaining_player_turns` elapses.
    UntilBeforeActorTurn {
        target_actor: String,
        remaining_player_turns: usize,
    },
    /// Hold until `target_actor` finishes `remaining_target_turns` turns, or `remaining_player_turns` elapses.
    UntilAfterActorTurn {
        target_actor: String,
        remaining_target_turns: usize,
        remaining_player_turns: usize,
    },
    /// Hold until the battle transitions past `start_wave` (only while a pending wave exists).
    UntilNextWave { start_wave: i32 },
    /// Hold until an ally's active Ult/transformation modifier (`modifier_uid`) ends
    /// (e.g. firing a support's AA Ult the instant a carry exits their transformed state),
    /// or `remaining_player_turns` elapses.
    UntilStateEnd {
        target_actor: String,
        modifier_uid: u64,
        remaining_player_turns: usize,
    },
    /// Hold until right before any living enemy takes its turn (e.g. DoT detonation before
    /// stack reset / enemy tick, or pre-enemy-turn interrupt), or `remaining_player_turns` elapses.
    #[allow(dead_code)]
    UntilBeforeEnemyTurn { remaining_player_turns: usize },
    /// Hold until `target_enemy` (or any living enemy when `None`) enters the broken state,
    /// or `remaining_player_turns` elapses.
    #[allow(dead_code)]
    UntilAfterEnemyBreak {
        target_enemy: Option<String>,
        remaining_player_turns: usize,
    },
    /// Hold until an Elation Time (`StartElationTime` / Aha) window finishes,
    /// or `remaining_player_turns` elapses.
    #[allow(dead_code)]
    UntilAfterElationTime {
        saw_elation_time: bool,
        remaining_player_turns: usize,
    },
    /// Hold until `target_memosprite` (or any memosprite when `None`) completes a turn or departs,
    /// or `remaining_player_turns` elapses.
    #[allow(dead_code)]
    UntilAfterMemospriteTurn {
        target_memosprite: Option<String>,
        remaining_player_turns: usize,
    },
}

impl HoldRule {
    /// Returns `true` for all semantic/anchored hold rules (`!NextTurn`).
    pub fn is_non_trivial(&self) -> bool {
        !matches!(self, Self::NextTurn)
    }

    /// Stable discriminant for deduplicating LNS hold-rule categories per actor.
    pub fn discriminant(&self) -> u8 {
        match self {
            Self::UntilNextWave { .. } => 0,
            Self::UntilStateEnd { .. } => 1,
            Self::UntilAfterActorTurn { .. } => 2,
            Self::UntilBeforeActorTurn { .. } => 3,
            Self::UntilBeforeEnemyTurn { .. } => 4,
            Self::UntilAfterEnemyBreak { .. } => 5,
            Self::UntilAfterElationTime { .. } => 6,
            Self::UntilAfterMemospriteTurn { .. } => 7,
            Self::NextTurn => 8,
        }
    }

    /// Compact single-token tag for CLI log lines (e.g. `after:流萤`, `state_end:流萤`).
    pub fn format_short(&self) -> Option<String> {
        match self {
            Self::NextTurn => None,
            Self::UntilBeforeActorTurn { target_actor, .. } => Some(format!("before:{target_actor}")),
            Self::UntilAfterActorTurn {
                target_actor,
                remaining_target_turns,
                ..
            } => {
                if *remaining_target_turns > 1 {
                    Some(format!("after:{target_actor}x{remaining_target_turns}"))
                } else {
                    Some(format!("after:{target_actor}"))
                }
            }
            Self::UntilNextWave { .. } => Some("next_wave".to_string()),
            Self::UntilStateEnd { target_actor, .. } => Some(format!("state_end:{target_actor}")),
            Self::UntilBeforeEnemyTurn { .. } => Some("before_enemy".to_string()),
            Self::UntilAfterEnemyBreak { target_enemy, .. } => match target_enemy {
                Some(e) => Some(format!("after_break:{e}")),
                None => Some("after_break".to_string()),
            },
            Self::UntilAfterElationTime { .. } => Some("after_elation".to_string()),
            Self::UntilAfterMemospriteTurn {
                target_memosprite, ..
            } => match target_memosprite {
                Some(m) => Some(format!("after_memo:{m}")),
                None => Some("after_memo".to_string()),
            },
        }
    }

    /// Human-readable Chinese description for `summarize_human_strategy` (`None` for `NextTurn`
    /// so consecutive 1-turn holds coalesce).
    pub fn format_human(&self) -> Option<String> {
        match self {
            Self::NextTurn => None,
            Self::UntilBeforeActorTurn { target_actor, .. } => {
                Some(format!("留大至 {target_actor} 行动前释放"))
            }
            Self::UntilAfterActorTurn {
                target_actor,
                remaining_target_turns,
                ..
            } => {
                if *remaining_target_turns > 1 {
                    Some(format!("留大至 {target_actor} 行动 {remaining_target_turns} 次后释放"))
                } else {
                    Some(format!("留大至 {target_actor} 行动后释放"))
                }
            }
            Self::UntilNextWave { .. } => Some("留大至下一波次释放".to_string()),
            Self::UntilStateEnd { target_actor, .. } => {
                Some(format!("留大至 {target_actor} 变身/强化状态结束后释放"))
            }
            Self::UntilBeforeEnemyTurn { .. } => Some("留大至敌方行动前释放".to_string()),
            Self::UntilAfterEnemyBreak { target_enemy, .. } => match target_enemy {
                Some(e) => Some(format!("留大至击破 {e} 韧性后释放")),
                None => Some("留大至敌方被击破后释放".to_string()),
            },
            Self::UntilAfterElationTime { .. } => Some("留大至阿哈时刻结束后释放".to_string()),
            Self::UntilAfterMemospriteTurn {
                target_memosprite, ..
            } => match target_memosprite {
                Some(m) => Some(format!("留大至忆灵 {m} 行动/退场后释放")),
                None => Some("留大至忆灵行动后释放".to_string()),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct UltDecision {
    pub actor: String,
    pub choice: UltChoice,
    /// Optional hold rule when `choice == UltChoice::Hold`.
    pub hold_rule: Option<HoldRule>,
    /// Optional explicit single-ally target for `FriendSelect` ultimates (e.g. Pearl Skill03).
    pub target: Option<String>,
    pub av: f64,
    pub wave: i32,
    #[allow(dead_code)]
    pub turn_seq: usize,
}

/// Equipment-driven action-advance search priors derived from `BattleSetupSpec`
/// (purely for search branching priority; all outcomes remain verified by `hsr_kernel`).
#[derive(Debug, Clone, Default)]
pub struct SolverPriors {
    /// Actors with self-advance-on-Ult builds (e.g. Eagle 4pc `110`):
    /// anchor `UntilAfterActorTurn { target_actor: self }` so Ult lands right after their own turn.
    pub self_aa_on_ult_actors: FxHashSet<String>,
    /// Actors with team-wide advance/speed-on-Ult builds (e.g. DDD `21018`, Messenger 4pc `114`):
    /// expand `UntilAfterActorTurn` to both the 1st and 2nd upcoming allies even in multi-ready windows.
    pub team_aa_on_ult_actors: FxHashSet<String>,
}

impl SolverPriors {
    pub fn from_setup(spec: &hsr_kernel::builder::BattleSetupSpec) -> Self {
        let mut out = Self::default();
        for m in &spec.team {
            if m.relic_sets.iter().any(|&(sid, req)| sid == 110 && req >= 4) {
                out.self_aa_on_ult_actors.insert(m.name.clone());
            }
            if (m.avatar_id == 1225 && m.eidolon >= 2)
                || m.avatar_id == 1309
                || m.light_cone_id == Some(21018)
                || m.relic_sets.iter().any(|&(sid, req)| sid == 114 && req >= 4)
            {
                out.team_aa_on_ult_actors.insert(m.name.clone());
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.self_aa_on_ult_actors.is_empty() && self.team_aa_on_ult_actors.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct BeamConfig {
    pub beam_width: usize,
    pub max_windows: usize,
    pub av_budget: f64,
    pub max_turns: usize,
    pub workers: usize,
    pub priors: SolverPriors,
    pub profile: Arc<CompositeProfile>,
}

impl Default for BeamConfig {
    fn default() -> Self {
        Self {
            beam_width: 6,
            max_windows: 28,
            av_budget: 450.0,
            max_turns: 400,
            workers: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 8),
            priors: SolverPriors::default(),
            profile: Arc::new(CompositeProfile::default()),
        }
    }
}

/// Safe dynamic upper-bound AV cutoff: truncates subsequent non-probe rollouts at
/// `best.final_av + 0.05` ONLY when an incumbent clear exists (`best.victory`) AND the
/// encounter is not an infinite-enemy / Pure Fiction score-maximization mode.
#[inline]
pub fn upper_bound_av_cutoff(
    best: &RolloutMetrics,
    av_budget: f64,
    has_infinite_enemy: bool,
) -> f64 {
    if best.victory && !has_infinite_enemy {
        (best.final_av + 0.05).min(av_budget)
    } else {
        av_budget
    }
}

fn sim_has_infinite_enemy(sim: &TurnSimulator) -> bool {
    sim.world
        .entities
        .iter()
        .any(|e| e.is_enemy && e.is_infinite_hp)
}

#[derive(Clone)]
pub struct BeamCandidate {
    pub metrics: RolloutMetrics,
    pub summary: BattleSummary,
    pub sim: TurnSimulator,
    pub decisions: Vec<UltDecision>,
    pub turn_flips: Vec<ActionFlip>,
}

pub struct BeamSearchResult {
    #[allow(dead_code)]
    pub baseline_metrics: RolloutMetrics,
    pub best_metrics: RolloutMetrics,
    pub best_summary: BattleSummary,
    pub best_sim: TurnSimulator,
    pub best_decisions: Vec<UltDecision>,
    /// Per-turn `Skill <-> Basic` flips discovered jointly inside Beam Search.
    pub best_turn_flips: Vec<ActionFlip>,
    /// Runner-up distinct Beam trajectory (different outcome and not a pure prefix extension of
    /// `best_*`) retained for bounded post-Beam refinement.
    pub runner_up: Option<BeamCandidate>,
    pub evaluations: usize,
    #[allow(dead_code)]
    pub windows_explored: usize,
    pub elapsed_ms: f64,
}

#[derive(PartialEq, Eq)]
struct DecisionKey<'a> {
    actor: &'a str,
    is_hold: bool,
    rule_disc: Option<u8>,
    target: Option<&'a str>,
    av_cents: i64,
}

#[derive(PartialEq, Eq)]
struct FlipKey<'a> {
    turn_idx: usize,
    actor: &'a str,
    to: &'a str,
}

fn decision_key(d: &UltDecision) -> DecisionKey<'_> {
    DecisionKey {
        actor: d.actor.as_str(),
        is_hold: d.choice == UltChoice::Hold,
        rule_disc: d.hold_rule.as_ref().map(HoldRule::discriminant),
        target: d.target.as_deref(),
        av_cents: (d.av * 100.0).round() as i64,
    }
}

fn flip_key(f: &ActionFlip) -> FlipKey<'_> {
    FlipKey {
        turn_idx: f.turn_idx,
        actor: f.actor.as_str(),
        to: f.to.as_str(),
    }
}

fn same_rollout_outcome(a: &RolloutMetrics, b: &RolloutMetrics) -> bool {
    a.victory == b.victory
        && a.defeat == b.defeat
        && (a.final_av * 100.0).round() as i64 == (b.final_av * 100.0).round() as i64
        && (a.player_damage / 100.0).round() as i64 == (b.player_damage / 100.0).round() as i64
}

fn is_beam_prefix(
    pref_dec: &[UltDecision],
    pref_flips: &[ActionFlip],
    full_dec: &[UltDecision],
    full_flips: &[ActionFlip],
) -> bool {
    if pref_dec.len() > full_dec.len() || pref_flips.len() > full_flips.len() {
        return false;
    }
    pref_dec
        .iter()
        .zip(full_dec.iter())
        .all(|(a, b)| decision_key(a) == decision_key(b))
        && pref_flips
            .iter()
            .zip(full_flips.iter())
            .all(|(a, b)| flip_key(a) == flip_key(b))
}

/// Returns `true` when candidate `a` represents a distinct search basin from `b`:
/// different `(victory, defeat, av_cents, dmg_100)` outcome AND neither trajectory is merely
/// a prefix extension of the other.
fn is_distinct_beam_path(
    a_dec: &[UltDecision],
    a_flips: &[ActionFlip],
    a_m: &RolloutMetrics,
    b_dec: &[UltDecision],
    b_flips: &[ActionFlip],
    b_m: &RolloutMetrics,
) -> bool {
    if same_rollout_outcome(a_m, b_m) {
        return false;
    }
    !is_beam_prefix(a_dec, a_flips, b_dec, b_flips)
        && !is_beam_prefix(b_dec, b_flips, a_dec, a_flips)
}

type BasinKey = (Option<usize>, Option<String>);

/// Structural basin signature for Beam frontier diversity capping:
/// `(first flipped turn index, first held actor)`.
fn structural_basin_key(decisions: &[UltDecision], turn_flips: &[ActionFlip]) -> BasinKey {
    let first_flip = turn_flips.iter().map(|f| f.turn_idx).min();
    let first_hold = decisions
        .iter()
        .find(|d| d.choice == UltChoice::Hold)
        .map(|d| d.actor.clone());
    (first_flip, first_hold)
}

#[derive(Clone)]
struct FrontierMeta {
    sig: FrontierKey,
    av_bucket: (bool, i64, i64),
    basin_key: BasinKey,
    has_flips: bool,
    last_was_hold: bool,
    last_was_turn_flip: bool,
    is_anchor_hold: bool,
    finished: bool,
}

/// Selects up to `beam_width` frontier indices from score-sorted `metas`, enforcing:
/// - exact outcome-signature deduplication (`sig`),
/// - `(victory, av_cents, w1_bucket)` cap of 2 (unless `has_infinite_enemy`),
/// - structural basin cap of `(beam_width / 2).max(2)` (backfilling from overflow only when
///   distinct basins < `beam_width`, prioritizing distinct-AV basin overflow over same-AV twins),
/// - diversity slot reservations: Hold (`w >= 2`), flipped E/A (`w >= 3`), anchor Hold (`w >= 4`),
///   and unflipped pure-hold trajectory (`w >= 4`).
fn prune_frontier_indices(
    metas: &[FrontierMeta],
    beam_width: usize,
    has_infinite_enemy: bool,
) -> Vec<usize> {
    let basin_cap = (beam_width / 2).max(2);
    let mut seen_sigs: FxHashSet<FrontierKey> = FxHashSet::default();
    let mut av_bucket_counts: FxHashMap<(bool, i64, i64), usize> = FxHashMap::default();
    let mut basin_counts: FxHashMap<BasinKey, usize> = FxHashMap::default();
    let mut basin_overflow: Vec<usize> = Vec::new();
    let mut av_overflow: Vec<usize> = Vec::new();
    let mut pruned: Vec<usize> = Vec::with_capacity(beam_width);

    let mut best_hold_fallback: Option<usize> = None;
    let mut best_anchor_hold_fallback: Option<usize> = None;
    let mut best_flip_fallback: Option<usize> = None;
    let mut best_unflipped_fallback: Option<usize> = None;

    for (pos, m) in metas.iter().enumerate() {
        if m.finished {
            continue;
        }
        if m.last_was_hold && best_hold_fallback.is_none() {
            best_hold_fallback = Some(pos);
        }
        if best_anchor_hold_fallback.is_none() && m.is_anchor_hold {
            best_anchor_hold_fallback = Some(pos);
        }
        if m.last_was_turn_flip && best_flip_fallback.is_none() {
            best_flip_fallback = Some(pos);
        }
        if !m.has_flips && best_unflipped_fallback.is_none() {
            best_unflipped_fallback = Some(pos);
        }
        if pruned.len() >= beam_width {
            continue;
        }
        if !seen_sigs.insert(m.sig.clone()) {
            continue;
        }
        let av_full = !has_infinite_enemy && *av_bucket_counts.get(&m.av_bucket).unwrap_or(&0) >= 2;
        if av_full {
            av_overflow.push(pos);
            continue;
        }
        let basin_full = *basin_counts.get(&m.basin_key).unwrap_or(&0) >= basin_cap;
        if basin_full {
            basin_overflow.push(pos);
            continue;
        }
        *av_bucket_counts.entry(m.av_bucket).or_insert(0) += 1;
        *basin_counts.entry(m.basin_key.clone()).or_insert(0) += 1;
        pruned.push(pos);
    }

    for pos in basin_overflow {
        if pruned.len() >= beam_width {
            break;
        }
        pruned.push(pos);
    }
    for pos in av_overflow {
        if pruned.len() >= beam_width {
            break;
        }
        pruned.push(pos);
    }

    let ensure_trait = |pruned: &mut Vec<usize>,
                        fallback: Option<usize>,
                        pred: fn(&FrontierMeta) -> bool| {
        let Some(fb) = fallback else { return };
        if pruned.is_empty() || pruned.iter().any(|&i| pred(&metas[i])) {
            return;
        }
        if pruned.len() >= beam_width {
            let hold_cnt = pruned.iter().filter(|&&i| metas[i].last_was_hold).count();
            let flip_cnt = pruned
                .iter()
                .filter(|&&i| metas[i].last_was_turn_flip)
                .count();
            let anchor_cnt = pruned.iter().filter(|&&i| metas[i].is_anchor_hold).count();
            let unflip_cnt = pruned.iter().filter(|&&i| !metas[i].has_flips).count();
            let drop_pos = pruned.iter().rposition(|&i| {
                let m = &metas[i];
                !(beam_width >= 2 && m.last_was_hold && hold_cnt <= 1)
                    && !(beam_width >= 3 && m.last_was_turn_flip && flip_cnt <= 1)
                    && !(beam_width >= 4 && m.is_anchor_hold && anchor_cnt <= 1)
                    && !(beam_width >= 4 && !m.has_flips && unflip_cnt <= 1)
            });
            if let Some(dp) = drop_pos {
                pruned.remove(dp);
            } else {
                return;
            }
        }
        pruned.push(fb);
    };

    if beam_width >= 2 {
        ensure_trait(&mut pruned, best_hold_fallback, |m| m.last_was_hold);
    }
    if beam_width >= 3 {
        ensure_trait(&mut pruned, best_flip_fallback, |m| m.last_was_turn_flip);
    }
    if beam_width >= 4 {
        ensure_trait(&mut pruned, best_anchor_hold_fallback, |m| m.is_anchor_hold);
        ensure_trait(&mut pruned, best_unflipped_fallback, |m| !m.has_flips);
    }
    pruned
}

#[derive(Clone)]
struct BeamNode {
    sim: TurnSimulator,
    decisions: Vec<UltDecision>,
    turn_flips: Vec<ActionFlip>,
    /// Actors explicitly held at the current step (1-turn or multi-turn target-anchored rules).
    held_rules: FxHashMap<String, HoldRule>,
    /// Bound `FriendSelect` targets to apply as soon as a held actor is released and casts Ult.
    pending_ult_targets: FxHashMap<String, String>,
    turns_taken: usize,
    player_turn_idx: usize,
    /// Avoids spawning redundant E/A branches on same-AV multi-press micro-steps (e.g. Sparxie Skill21).
    last_branched_turn: Option<(String, i64)>,
    last_was_hold: bool,
    last_was_turn_flip: bool,
    finished: bool,
}

enum DecisionWindow {
    UltReady {
        ready_actors: Vec<String>,
    },
    PlayerTurn {
        actor: String,
        default_kind: ActionKind,
        alt_kind: ActionKind,
    },
}

fn has_living_side(sim: &TurnSimulator, is_enemy: bool) -> bool {
    sim.world.entities.iter().any(|e| {
        e.is_enemy == is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn is_living_actor(sim: &TurnSimulator, name: &str) -> bool {
    sim.world.get_entity(name).is_some_and(|e| {
        !e.is_departed && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn is_living_enemy_name(sim: &TurnSimulator, name: &str) -> bool {
    sim.world.get_entity(name).is_some_and(|e| {
        e.is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn is_enemy_broken_or_missing(sim: &TurnSimulator, target_enemy: Option<&str>) -> bool {
    match target_enemy {
        Some(name) => sim
            .world
            .get_entity(name)
            .is_none_or(|e| e.is_departed || (!e.is_infinite_hp && e.current_hp <= 0.0) || e.is_broken),
        None => sim.world.entities.iter().any(|e| {
            e.is_enemy
                && !e.is_countdown
                && !e.is_battle_event
                && !e.is_stage_controller
                && !e.is_departed
                && (e.current_hp > 0.0 || e.is_infinite_hp)
                && e.is_broken
        }),
    }
}

fn is_memosprite_actor(sim: &TurnSimulator, name: &str) -> bool {
    sim.world
        .get_entity(name)
        .is_some_and(|e| !e.is_enemy && e.is_memosprite)
}

fn is_micro_step_turn(
    sim: &TurnSimulator,
    actor: &str,
    av_bucket: i64,
    last_turn: Option<&(String, i64)>,
    profile: &CompositeProfile,
) -> bool {
    last_turn.is_some_and(|(a, b)| a == actor && *b == av_bucket)
        || profile.is_micro_step(sim, actor)
}

fn all_ready_unheld_ults(
    sim: &TurnSimulator,
    held_rules: &FxHashMap<String, HoldRule>,
    profile: &CompositeProfile,
) -> Vec<String> {
    let mut out = Vec::new();
    for e in &sim.world.entities {
        if !e.is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
            && !held_rules.contains_key(&e.name)
            && sim.can_cast_ultimate(&e.name)
        {
            out.push(e.name.clone());
        }
    }
    profile.order_ready_ults(sim, &mut out);
    out
}

fn first_ready_unheld_ult(
    sim: &TurnSimulator,
    held_rules: &FxHashMap<String, HoldRule>,
    profile: &CompositeProfile,
) -> Option<String> {
    all_ready_unheld_ults(sim, held_rules, profile).into_iter().next()
}

fn clear_next_turn_holds(held_rules: &mut FxHashMap<String, HoldRule>) {
    held_rules.retain(|_, r| !matches!(r, HoldRule::NextTurn));
}

fn release_holds_before_step(
    sim: &mut TurnSimulator,
    held_rules: &mut FxHashMap<String, HoldRule>,
) {
    if held_rules.is_empty() {
        return;
    }
    let next_actor = sim.peek_next_actor();
    held_rules.retain(|_, rule| match rule {
        HoldRule::NextTurn => true,
        HoldRule::UntilBeforeActorTurn {
            target_actor,
            remaining_player_turns,
        } => {
            *remaining_player_turns > 0
                && is_living_actor(sim, target_actor)
                && next_actor.as_deref() != Some(target_actor.as_str())
        }
        HoldRule::UntilAfterActorTurn {
            target_actor,
            remaining_target_turns,
            remaining_player_turns,
        } => {
            *remaining_target_turns > 0
                && *remaining_player_turns > 0
                && is_living_actor(sim, target_actor)
        }
        HoldRule::UntilNextWave { start_wave } => {
            sim.world.current_wave <= *start_wave && sim.world.pending_wave_count > 0
        }
        HoldRule::UntilStateEnd {
            target_actor,
            modifier_uid,
            remaining_player_turns,
        } => {
            *remaining_player_turns > 0
                && is_living_actor(sim, target_actor)
                && sim.world.modifier_engine.get_modifier(*modifier_uid).is_some()
        }
        HoldRule::UntilBeforeEnemyTurn {
            remaining_player_turns,
        } => {
            *remaining_player_turns > 0
                && next_actor
                    .as_deref()
                    .is_none_or(|a| !is_living_enemy_name(sim, a))
        }
        HoldRule::UntilAfterEnemyBreak {
            target_enemy,
            remaining_player_turns,
        } => {
            *remaining_player_turns > 0 && !is_enemy_broken_or_missing(sim, target_enemy.as_deref())
        }
        HoldRule::UntilAfterElationTime {
            saw_elation_time,
            remaining_player_turns,
        } => {
            if sim.world.in_elation_time {
                *saw_elation_time = true;
                true
            } else {
                !*saw_elation_time && *remaining_player_turns > 0
            }
        }
        HoldRule::UntilAfterMemospriteTurn {
            target_memosprite,
            remaining_player_turns,
        } => {
            *remaining_player_turns > 0
                && target_memosprite
                    .as_deref()
                    .is_none_or(|m| is_living_actor(sim, m))
        }
    });
}

fn tick_holds_after_step(
    sim: &mut TurnSimulator,
    held_rules: &mut FxHashMap<String, HoldRule>,
    acted_actor: Option<&str>,
    was_player: bool,
    prev_av: f64,
    prev_wave: i32,
) {
    if held_rules.is_empty() {
        return;
    }
    let turn_advanced = sim.world.current_av > prev_av + 1e-4
        || sim.world.current_wave != prev_wave
        || acted_actor != sim.peek_next_actor().as_deref();
    held_rules.retain(|_, rule| match rule {
        HoldRule::NextTurn => !turn_advanced,
        HoldRule::UntilBeforeActorTurn {
            target_actor,
            remaining_player_turns,
        } => {
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_player_turns > 0 && is_living_actor(sim, target_actor)
        }
        HoldRule::UntilAfterActorTurn {
            target_actor,
            remaining_target_turns,
            remaining_player_turns,
        } => {
            if acted_actor == Some(target_actor.as_str()) {
                *remaining_target_turns = remaining_target_turns.saturating_sub(1);
            }
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_target_turns > 0
                && *remaining_player_turns > 0
                && is_living_actor(sim, target_actor)
        }
        HoldRule::UntilNextWave { start_wave } => {
            sim.world.current_wave <= *start_wave && sim.world.pending_wave_count > 0
        }
        HoldRule::UntilStateEnd {
            target_actor,
            modifier_uid,
            remaining_player_turns,
        } => {
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_player_turns > 0
                && is_living_actor(sim, target_actor)
                && sim.world.modifier_engine.get_modifier(*modifier_uid).is_some()
        }
        HoldRule::UntilBeforeEnemyTurn {
            remaining_player_turns,
        } => {
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_player_turns > 0
        }
        HoldRule::UntilAfterEnemyBreak {
            target_enemy,
            remaining_player_turns,
        } => {
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_player_turns > 0 && !is_enemy_broken_or_missing(sim, target_enemy.as_deref())
        }
        HoldRule::UntilAfterElationTime {
            saw_elation_time,
            remaining_player_turns,
        } => {
            if sim.world.in_elation_time {
                *saw_elation_time = true;
            }
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_player_turns > 0 && (!*saw_elation_time || sim.world.in_elation_time)
        }
        HoldRule::UntilAfterMemospriteTurn {
            target_memosprite,
            remaining_player_turns,
        } => {
            let memo_acted = acted_actor.is_some_and(|a| match target_memosprite.as_deref() {
                Some(m) => a == m,
                None => is_memosprite_actor(sim, a),
            });
            if memo_acted {
                return false;
            }
            if was_player && turn_advanced {
                *remaining_player_turns = remaining_player_turns.saturating_sub(1);
            }
            *remaining_player_turns > 0
                && target_memosprite
                    .as_deref()
                    .is_none_or(|m| is_living_actor(sim, m))
        }
    });
}

fn active_transform_states(sim: &TurnSimulator, exclude_actor: &str) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for e in &sim.world.entities {
        if !is_living_actor(sim, &e.name) || e.name == exclude_actor {
            continue;
        }
        if let Some(uids) = sim.world.modifier_engine.by_owner.get(&e.name) {
            for &uid in uids {
                if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                    let is_endurance_ultra =
                        m.behavior_flags.contains("Endurance") && m.name.ends_with("_Ultra");
                    let disables_ultra = m.sub_modifier_links.iter().any(|(_, sub_name, _)| {
                        sub_name.to_ascii_lowercase().contains("disableultra")
                    });
                    if !m.is_halo && (is_endurance_ultra || disables_ultra) {
                        out.push((e.name.clone(), uid));
                        break;
                    }
                }
            }
        }
    }
    out
}

fn insert_hold_from_decision(
    held_rules: &mut FxHashMap<String, HoldRule>,
    actor: String,
    decision: Option<&UltDecision>,
) {
    let rule = decision
        .and_then(|d| d.hold_rule.clone())
        .unwrap_or(HoldRule::NextTurn);
    held_rules.insert(actor, rule);
}

fn upcoming_allies_by_av(sim: &TurnSimulator, exclude_actor: &str) -> Vec<String> {
    let mut cands: Vec<(f64, String)> = sim
        .world
        .entities
        .iter()
        .filter(|e| {
            !e.is_enemy
                && !e.is_countdown
                && !e.is_battle_event
                && !e.is_stage_controller
                && !e.is_departed
                && (e.current_hp > 0.0 || e.is_infinite_hp)
                && e.name != exclude_actor
                && is_controllable_player_avatar(sim, &e.name)
        })
        .map(|e| {
            let eff_spd = sim
                .world
                .calculate_entity_stat_ref(&e.name, hsr_kernel::status::StatType::Speed, false, None);
            let spd = if eff_spd.is_finite() && eff_spd > 1.0 {
                eff_spd
            } else {
                e.base_speed.max(1.0)
            };
            let eta = e.distance_remaining.max(0.0) / spd;
            (eta, e.name.clone())
        })
        .collect();
    cands.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
    cands.into_iter().map(|(_, n)| n).collect()
}

/// Advance a `BeamNode` with `auto_ult = false` until either:
/// - a living ally is ready to cast Ultimate (and not suppressed by `held_rules`);
/// - a controllable player avatar reaches a turn where both `Skill` and `Basic` are legal; or
/// - the battle terminates (victory, defeat, AV budget, or max_turns), returning `Ok(None)`.
fn advance_to_next_decision_window(
    node: &mut BeamNode,
    av_budget: f64,
    max_turns: usize,
    profile: &CompositeProfile,
) -> Result<Option<DecisionWindow>, String> {
    node.sim.auto_ult = false;
    node.sim.world.auto_ult = false;

    loop {
        if !has_living_side(&node.sim, true) || !has_living_side(&node.sim, false) {
            node.finished = true;
            return Ok(None);
        }
        release_holds_before_step(&mut node.sim, &mut node.held_rules);
        let ready = all_ready_unheld_ults(&node.sim, &node.held_rules, profile);
        if !ready.is_empty() {
            return Ok(Some(DecisionWindow::UltReady {
                ready_actors: ready,
            }));
        }
        if node.turns_taken >= max_turns {
            node.finished = true;
            return Ok(None);
        }
        let next_av = node.sim.peek_landing_av();
        if next_av > av_budget + 1e-6 {
            node.finished = true;
            return Ok(None);
        }

        let prev_actor = node.sim.peek_next_actor();
        if let Some(ref actor) = prev_actor {
            if is_controllable_player_avatar(&node.sim, actor) {
                let av_bucket = (next_av * 100.0).round() as i64;
                let same_micro_step = is_micro_step_turn(
                    &node.sim,
                    actor,
                    av_bucket,
                    node.last_branched_turn.as_ref(),
                    profile,
                );
                if !same_micro_step {
                    let default_kind = infer_default_player_action(&node.sim, actor);
                    let can_skill = node.sim.world.can_consume_sp_with_boost(actor, 1);
                    let alt_kind = match default_kind {
                        ActionKind::Skill => Some(ActionKind::Basic),
                        ActionKind::Basic if can_skill => Some(ActionKind::Skill),
                        _ => None,
                    };
                    if let Some(alt) = alt_kind {
                        return Ok(Some(DecisionWindow::PlayerTurn {
                            actor: actor.clone(),
                            default_kind,
                            alt_kind: alt,
                        }));
                    }
                }
            }
        }

        // Advance one turn with auto_ult disabled so ult/turn windows are caught explicitly.
        let prev_av = node.sim.world.current_av;
        let prev_wave = node.sim.world.current_wave;
        let was_player = prev_actor
            .as_deref()
            .is_some_and(|a| is_controllable_player_avatar(&node.sim, a));
        if node.sim.step(None, None)?.is_none() {
            node.finished = true;
            return Ok(None);
        }
        node.turns_taken += 1;
        if was_player {
            node.player_turn_idx += 1;
        }
        tick_holds_after_step(
            &mut node.sim,
            &mut node.held_rules,
            prev_actor.as_deref(),
            was_player,
            prev_av,
            prev_wave,
        );
    }
}

fn cast_ready_ults_with_pending(
    sim: &mut TurnSimulator,
    held_rules: &mut FxHashMap<String, HoldRule>,
    pending_ult_targets: &mut FxHashMap<String, String>,
    profile: &CompositeProfile,
) -> Result<(), String> {
    let mut ult_guard = 0usize;
    while ult_guard < 16 {
        ult_guard += 1;
        let Some(u) = first_ready_unheld_ult(sim, held_rules, profile) else {
            break;
        };
        let tgt_arg = pending_ult_targets.remove(&u).map(|t| vec![t]);
        if sim.cast_ultimate(&u, tgt_arg)? {
            clear_next_turn_holds(held_rules);
        } else {
            held_rules.insert(u, HoldRule::NextTurn);
        }
    }
    Ok(())
}

/// Complete a cloned `BeamNode` using fast `auto_ult = true` rollout to battle end.
/// While `node.held_rules` is non-empty, executes turns with held actors suppressed (while
/// casting any other unheld ready ultimates) until all hold rules release or expire.
fn complete_rollout(
    node: &BeamNode,
    policies: &[(String, String)],
    av_budget: f64,
    max_turns: usize,
    profile: &CompositeProfile,
) -> Result<(RolloutMetrics, BattleSummary, TurnSimulator), String> {
    let t0 = Instant::now();
    let mut sim = node.sim.clone();
    let mut turns_taken = node.turns_taken;
    let mut held_rules = node.held_rules.clone();
    let mut pending_ult_targets = node.pending_ult_targets.clone();
    while !node.finished
        && !held_rules.is_empty()
        && has_living_side(&sim, true)
        && has_living_side(&sim, false)
        && turns_taken < max_turns
        && sim.peek_landing_av() <= av_budget + 1e-6
    {
        sim.auto_ult = false;
        sim.world.auto_ult = false;
        release_holds_before_step(&mut sim, &mut held_rules);
        cast_ready_ults_with_pending(&mut sim, &mut held_rules, &mut pending_ult_targets, profile)?;
        if held_rules.is_empty()
            || !has_living_side(&sim, true)
            || !has_living_side(&sim, false)
            || sim.peek_landing_av() > av_budget + 1e-6
        {
            break;
        }
        let prev_av = sim.world.current_av;
        let prev_wave = sim.world.current_wave;
        let prev_actor = sim.peek_next_actor();
        let was_player = prev_actor
            .as_deref()
            .is_some_and(|a| is_controllable_player_avatar(&sim, a));
        if sim.step(None, None)?.is_some() {
            turns_taken += 1;
            tick_holds_after_step(
                &mut sim,
                &mut held_rules,
                prev_actor.as_deref(),
                was_player,
                prev_av,
                prev_wave,
            );
        } else {
            break;
        }
    }
    if !node.finished
        && !pending_ult_targets.is_empty()
        && has_living_side(&sim, true)
        && has_living_side(&sim, false)
        && sim.peek_landing_av() <= av_budget + 1e-6
    {
        sim.auto_ult = false;
        sim.world.auto_ult = false;
        release_holds_before_step(&mut sim, &mut held_rules);
        cast_ready_ults_with_pending(&mut sim, &mut held_rules, &mut pending_ult_targets, profile)?;
    }
    sim.auto_ult = true;
    sim.world.auto_ult = true;
    let remaining = if node.finished {
        0
    } else {
        max_turns.saturating_sub(turns_taken).max(1)
    };
    let summary = sim.run_until_av(av_budget, remaining)?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let metrics = collect_metrics(&sim, &summary, policies.to_vec(), elapsed_ms);
    Ok((metrics, summary, sim))
}

fn evaluate_frontier_parallel(
    candidates: &[BeamNode],
    policies: &[(String, String)],
    av_budget: f64,
    max_turns: usize,
    workers: usize,
    profile: &CompositeProfile,
) -> Result<Vec<(usize, RolloutMetrics, BattleSummary, TurnSimulator)>, String> {
    let n_jobs = workers.max(1).min(candidates.len().max(1));
    if n_jobs <= 1 || candidates.len() <= 1 {
        let mut out = Vec::with_capacity(candidates.len());
        for (idx, node) in candidates.iter().enumerate() {
            let (m, s, sim) = complete_rollout(node, policies, av_budget, max_turns, profile)?;
            out.push((idx, m, s, sim));
        }
        return Ok(out);
    }

    // Use a fixed per-frontier `av_budget` (no mid-frontier tightening) so multi-step Beam
    // pruning is 100% deterministic and never prematurely drops stepping-stone prefixes.
    // Clone owned BeamNodes into a Mutex work queue (TurnSimulator is Send, not Sync).
    let work_queue: Mutex<Vec<(usize, BeamNode)>> = Mutex::new(
        candidates
            .iter()
            .enumerate()
            .rev()
            .map(|(i, n)| (i, n.clone()))
            .collect(),
    );
    let results: Mutex<Vec<(usize, RolloutMetrics, BattleSummary, TurnSimulator)>> =
        Mutex::new(Vec::with_capacity(candidates.len()));
    let first_err: Mutex<Option<String>> = Mutex::new(None);

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let work_queue = &work_queue;
            let results = &results;
            let first_err = &first_err;
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let item = { work_queue.lock().unwrap().pop() };
                    let Some((idx, node)) = item else {
                        break;
                    };
                    match complete_rollout(&node, policies, av_budget, max_turns, profile) {
                        Ok((m, sum, sim)) => {
                            results.lock().unwrap().push((idx, m, sum, sim));
                        }
                        Err(e) => {
                            let mut eg = first_err.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(e);
                            }
                            break;
                        }
                    }
                })
                .expect("spawn beam worker");
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    Ok(results.into_inner().unwrap())
}

/// Run state-cloning Joint Decision Beam Search (Ultimate timing + per-turn E/A)
/// for a given `base_sim` and team policies.
pub fn beam_search_ult_timing(
    base_sim: &TurnSimulator,
    policies: Vec<(String, String)>,
    cfg: &BeamConfig,
) -> Result<BeamSearchResult, String> {
    beam_search_ult_timing_with_progress(base_sim, policies, cfg, None)
}

/// Same as `beam_search_ult_timing`, with an optional per-window progress callback
/// `cb(window_explored, max_windows, evaluations, &best_metrics) -> bool` (return `false` to cancel).
pub fn beam_search_ult_timing_with_progress(
    base_sim: &TurnSimulator,
    policies: Vec<(String, String)>,
    cfg: &BeamConfig,
    mut on_window: Option<&mut dyn FnMut(usize, usize, usize, &RolloutMetrics) -> bool>,
) -> Result<BeamSearchResult, String> {
    let t0 = Instant::now();
    let beam_width = cfg.beam_width.max(1);

    // Prepare root simulator with requested policies applied.
    // Disable `auto_ult` BEFORE `start_battle(false)` so 0.00 AV opening ultimates are caught
    // as explicit Beam decision windows instead of firing silently during battle startup.
    let mut root_sim = base_sim.clone();
    root_sim.auto_ult = false;
    root_sim.world.auto_ult = false;
    for (name, pol) in &policies {
        if let Some(e) = root_sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    if !root_sim.battle_started {
        root_sim.start_battle(false)?;
    }

    let root_node = BeamNode {
        sim: root_sim,
        decisions: Vec::new(),
        turn_flips: Vec::new(),
        held_rules: FxHashMap::default(),
        pending_ult_targets: FxHashMap::default(),
        turns_taken: 0,
        player_turn_idx: 0,
        last_branched_turn: None,
        last_was_hold: false,
        last_was_turn_flip: false,
        finished: false,
    };

    let profile = cfg.profile.as_ref();
    let has_infinite_enemy = sim_has_infinite_enemy(&root_node.sim);

    // Baseline = standard auto_ult = true rollout from t = 0.
    let (baseline_metrics, mut best_summary, mut best_sim) =
        complete_rollout(&root_node, &policies, cfg.av_budget, cfg.max_turns, profile)?;
    let mut best_metrics = baseline_metrics.clone();
    let mut best_decisions: Vec<UltDecision> = Vec::new();
    let mut best_turn_flips: Vec<ActionFlip> = Vec::new();
    let mut runner_up: Option<BeamCandidate> = None;
    let mut evaluations = 1usize;

    let mut frontier: Vec<BeamNode> = vec![root_node];
    let mut windows_explored = 0usize;
    // Joint Beam covers both Ult windows and controllable player turns; scale step budget
    // with av_budget so long 250-450 AV battles still branch in late waves.
    let av_scale = (cfg.av_budget / 160.0).clamp(1.0, 2.5);
    let joint_step_limit = ((cfg.max_windows as f64) * av_scale).round() as usize
        + (cfg.max_windows / 2).max(10);

    for _ in 0..joint_step_limit {
        // Allow lookahead slack (+25 AV) during Beam frontier expansion so intermediate
        // partial-prefix holds that need 1–2 more decisions before overtaking are not
        // prematurely killed as timeouts and dropped from the frontier.
        let eff_av_budget = if best_metrics.victory && !has_infinite_enemy {
            (best_metrics.final_av + 25.0).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };
        let mut next_candidates: Vec<BeamNode> = Vec::new();
        let mut any_branched = false;

        for mut node in frontier {
            if node.finished {
                continue;
            }
            match advance_to_next_decision_window(&mut node, eff_av_budget, cfg.max_turns, profile)? {
                Some(DecisionWindow::UltReady { ready_actors }) => {
                    any_branched = true;
                    let cur_av = node.sim.world.current_av;
                    let cur_wave = node.sim.world.current_wave;
                    let cur_seq = node.sim.turn_log.len();
                    let cur_av_bucket = (cur_av * 100.0).round() as i64;

                    // Branch A: Cast immediately. When 2+ allies are ready at the exact same AV,
                    // branch on casting ANY ready ally first (ordered by `profile.order_ready_ults`).
                    for actor in &ready_actors {
                        if has_friend_select_ult(&node.sim, actor) {
                            let raw_allies = friend_select_ult_allies(&node.sim, actor);
                            let allies =
                                profile.ally_target_candidates(&node.sim, actor, true, raw_allies);
                            for ally in allies {
                                let mut cast_node = node.clone();
                                if cast_node
                                    .sim
                                    .cast_ultimate(actor, Some(vec![ally.clone()]))?
                                {
                                    clear_next_turn_holds(&mut cast_node.held_rules);
                                    cast_node.pending_ult_targets.remove(actor);
                                    cast_node.last_was_hold = false;
                                    cast_node.last_was_turn_flip = false;
                                    cast_node.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Cast,
                                        hold_rule: None,
                                        target: Some(ally),
                                        av: cur_av,
                                        wave: cur_wave,
                                        turn_seq: cur_seq,
                                    });
                                    next_candidates.push(cast_node);
                                }
                            }
                        } else {
                            let mut cast_node = node.clone();
                            if cast_node.sim.cast_ultimate(actor, None)? {
                                clear_next_turn_holds(&mut cast_node.held_rules);
                                cast_node.pending_ult_targets.remove(actor);
                                cast_node.last_was_hold = false;
                                cast_node.last_was_turn_flip = false;
                                cast_node.decisions.push(UltDecision {
                                    actor: actor.clone(),
                                    choice: UltChoice::Cast,
                                    hold_rule: None,
                                    target: None,
                                    av: cur_av,
                                    wave: cur_wave,
                                    turn_seq: cur_seq,
                                });
                                next_candidates.push(cast_node);
                            }
                        }
                    }

                    // Branch B: Selective Hold (1-turn + target-anchored multi-turn holds).
                    // When 3+ allies are ready at the same AV, include the first 2 and the
                    // last-ordered actor (deduped, max 3) so carries/detonators placed after
                    // supports by `profile.order_ready_ults` still get single-hold branches.
                    let mut hold_single_actors: Vec<&String> =
                        ready_actors.iter().take(2).collect();
                    if ready_actors.len() >= 3 {
                        if let Some(last) = ready_actors.last() {
                            if !hold_single_actors.contains(&last) {
                                hold_single_actors.push(last);
                            }
                        }
                    }
                    for actor in hold_single_actors {
                        let mut emitted_rules: Vec<(HoldRule, Option<String>)> = Vec::new();
                        // Guard against identical-AV `NextTurn` hold clone loops (>2 consecutive
                        // NextTurn holds by the same actor at the exact same AV).
                        let same_av_next_turn_holds = node
                            .decisions
                            .iter()
                            .rev()
                            .take_while(|d| {
                                d.choice == UltChoice::Hold
                                    && matches!(d.hold_rule, None | Some(HoldRule::NextTurn))
                                    && (d.av * 100.0).round() as i64 == cur_av_bucket
                            })
                            .filter(|d| d.actor == *actor)
                            .count();
                        if same_av_next_turn_holds < 2 {
                            emitted_rules.push((HoldRule::NextTurn, None));
                            let mut hold_node = node.clone();
                            hold_node
                                .held_rules
                                .insert(actor.clone(), HoldRule::NextTurn);
                            hold_node.last_was_hold = true;
                            hold_node.last_was_turn_flip = false;
                            hold_node.decisions.push(UltDecision {
                                actor: actor.clone(),
                                choice: UltChoice::Hold,
                                hold_rule: Some(HoldRule::NextTurn),
                                target: None,
                                av: cur_av,
                                wave: cur_wave,
                                turn_seq: cur_seq,
                            });
                            next_candidates.push(hold_node);
                        }

                        if beam_width >= 4 {
                            let is_friend_sel = has_friend_select_ult(&node.sim, actor);
                            let upcoming = upcoming_allies_by_av(&node.sim, actor);
                            let next_actor_now = node.sim.peek_next_actor();
                            if let Some(tgt) = upcoming.first() {
                                if next_actor_now.as_deref() != Some(tgt.as_str()) {
                                    let rule = HoldRule::UntilBeforeActorTurn {
                                        target_actor: tgt.clone(),
                                        remaining_player_turns: 4,
                                    };
                                    emitted_rules.push((rule.clone(), None));
                                    let mut h_before = node.clone();
                                    h_before.held_rules.insert(actor.clone(), rule.clone());
                                    h_before.last_was_hold = true;
                                    h_before.last_was_turn_flip = false;
                                    h_before.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Hold,
                                        hold_rule: Some(rule),
                                        target: None,
                                        av: cur_av,
                                        wave: cur_wave,
                                        turn_seq: cur_seq,
                                    });
                                    next_candidates.push(h_before);
                                }
                                let rule_after = HoldRule::UntilAfterActorTurn {
                                    target_actor: tgt.clone(),
                                    remaining_target_turns: 1,
                                    remaining_player_turns: 4,
                                };
                                let mut h_after = node.clone();
                                h_after
                                    .held_rules
                                    .insert(actor.clone(), rule_after.clone());
                                let bound_tgt = if is_friend_sel {
                                    h_after.pending_ult_targets.insert(actor.clone(), tgt.clone());
                                    Some(tgt.clone())
                                } else {
                                    None
                                };
                                emitted_rules.push((rule_after.clone(), bound_tgt.clone()));
                                h_after.last_was_hold = true;
                                h_after.last_was_turn_flip = false;
                                h_after.decisions.push(UltDecision {
                                    actor: actor.clone(),
                                    choice: UltChoice::Hold,
                                    hold_rule: Some(rule_after),
                                    target: bound_tgt,
                                    av: cur_av,
                                    wave: cur_wave,
                                    turn_seq: cur_seq,
                                });
                                next_candidates.push(h_after);
                            }
                            if cfg.priors.self_aa_on_ult_actors.contains(actor) {
                                let dist_rem = node
                                    .sim
                                    .world
                                    .get_entity(actor)
                                    .map(|e| e.distance_remaining)
                                    .unwrap_or(10000.0);
                                if dist_rem < 9000.0 {
                                    let rule_self = HoldRule::UntilAfterActorTurn {
                                        target_actor: actor.clone(),
                                        remaining_target_turns: 1,
                                        remaining_player_turns: 4,
                                    };
                                    emitted_rules.push((rule_self.clone(), None));
                                    let mut h_self = node.clone();
                                    h_self.held_rules.insert(actor.clone(), rule_self.clone());
                                    h_self.last_was_hold = true;
                                    h_self.last_was_turn_flip = false;
                                    h_self.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Hold,
                                        hold_rule: Some(rule_self),
                                        target: None,
                                        av: cur_av,
                                        wave: cur_wave,
                                        turn_seq: cur_seq,
                                    });
                                    next_candidates.push(h_self);
                                }
                            }
                            if ready_actors.len() == 1
                                || is_friend_sel
                                || cfg.priors.team_aa_on_ult_actors.contains(actor)
                            {
                                if let Some(tgt2) = upcoming.get(1) {
                                    let rule_after2 = HoldRule::UntilAfterActorTurn {
                                        target_actor: tgt2.clone(),
                                        remaining_target_turns: 1,
                                        remaining_player_turns: 5,
                                    };
                                    let mut h_after2 = node.clone();
                                    h_after2
                                        .held_rules
                                        .insert(actor.clone(), rule_after2.clone());
                                    let bound_tgt2 = if is_friend_sel {
                                        h_after2
                                            .pending_ult_targets
                                            .insert(actor.clone(), tgt2.clone());
                                        Some(tgt2.clone())
                                    } else {
                                        None
                                    };
                                    emitted_rules.push((rule_after2.clone(), bound_tgt2.clone()));
                                    h_after2.last_was_hold = true;
                                    h_after2.last_was_turn_flip = false;
                                    h_after2.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Hold,
                                        hold_rule: Some(rule_after2),
                                        target: bound_tgt2,
                                        av: cur_av,
                                        wave: cur_wave,
                                        turn_seq: cur_seq,
                                    });
                                    next_candidates.push(h_after2);
                                }
                            }
                            if beam_width >= 6
                                && cfg.priors.team_aa_on_ult_actors.contains(actor)
                            {
                                if let Some(tgt1) = upcoming.first() {
                                    let rule_after_2t = HoldRule::UntilAfterActorTurn {
                                        target_actor: tgt1.clone(),
                                        remaining_target_turns: 2,
                                        remaining_player_turns: 6,
                                    };
                                    emitted_rules.push((rule_after_2t.clone(), None));
                                    let mut h_after_2t = node.clone();
                                    h_after_2t
                                        .held_rules
                                        .insert(actor.clone(), rule_after_2t.clone());
                                    h_after_2t.last_was_hold = true;
                                    h_after_2t.last_was_turn_flip = false;
                                    h_after_2t.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Hold,
                                        hold_rule: Some(rule_after_2t),
                                        target: None,
                                        av: cur_av,
                                        wave: cur_wave,
                                        turn_seq: cur_seq,
                                    });
                                    next_candidates.push(h_after_2t);
                                }
                            }
                            if beam_width >= 4
                                && (is_friend_sel || cfg.priors.team_aa_on_ult_actors.contains(actor))
                            {
                                for (st_actor, st_uid) in active_transform_states(&node.sim, actor) {
                                    let rule_state = HoldRule::UntilStateEnd {
                                        target_actor: st_actor.clone(),
                                        modifier_uid: st_uid,
                                        remaining_player_turns: 16,
                                    };
                                    let mut h_state = node.clone();
                                    h_state.held_rules.insert(actor.clone(), rule_state.clone());
                                    let bound_st = if is_friend_sel {
                                        h_state
                                            .pending_ult_targets
                                            .insert(actor.clone(), st_actor.clone());
                                        Some(st_actor)
                                    } else {
                                        None
                                    };
                                    emitted_rules.push((rule_state.clone(), bound_st.clone()));
                                    h_state.last_was_hold = true;
                                    h_state.last_was_turn_flip = false;
                                    h_state.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Hold,
                                        hold_rule: Some(rule_state),
                                        target: bound_st,
                                        av: cur_av,
                                        wave: cur_wave,
                                        turn_seq: cur_seq,
                                    });
                                    next_candidates.push(h_state);
                                }
                            }
                            if node.sim.world.pending_wave_count > 0 {
                                let rule_wave = HoldRule::UntilNextWave {
                                    start_wave: cur_wave,
                                };
                                emitted_rules.push((rule_wave.clone(), None));
                                let mut h_wave = node.clone();
                                h_wave.held_rules.insert(actor.clone(), rule_wave.clone());
                                h_wave.last_was_hold = true;
                                h_wave.last_was_turn_flip = false;
                                h_wave.decisions.push(UltDecision {
                                    actor: actor.clone(),
                                    choice: UltChoice::Hold,
                                    hold_rule: Some(rule_wave),
                                    target: None,
                                    av: cur_av,
                                    wave: cur_wave,
                                    turn_seq: cur_seq,
                                });
                                next_candidates.push(h_wave);
                            }
                            for (p_rule, p_tgt) in
                                profile.priority_hold_rules(&node.sim, actor, &upcoming)
                            {
                                let key = (p_rule.clone(), p_tgt.clone());
                                if emitted_rules.contains(&key) {
                                    continue;
                                }
                                emitted_rules.push(key);
                                let mut h_prof = node.clone();
                                h_prof.held_rules.insert(actor.clone(), p_rule.clone());
                                if let Some(ref pt) = p_tgt {
                                    h_prof
                                        .pending_ult_targets
                                        .insert(actor.clone(), pt.clone());
                                }
                                h_prof.last_was_hold = true;
                                h_prof.last_was_turn_flip = false;
                                h_prof.decisions.push(UltDecision {
                                    actor: actor.clone(),
                                    choice: UltChoice::Hold,
                                    hold_rule: Some(p_rule),
                                    target: p_tgt,
                                    av: cur_av,
                                    wave: cur_wave,
                                    turn_seq: cur_seq,
                                });
                                next_candidates.push(h_prof);
                            }
                        }
                    }
                    if ready_actors.len() >= 2 {
                        let mut hold_all = node;
                        hold_all.last_was_hold = true;
                        hold_all.last_was_turn_flip = false;
                        for actor in ready_actors {
                            hold_all
                                .held_rules
                                .insert(actor.clone(), HoldRule::NextTurn);
                            hold_all.decisions.push(UltDecision {
                                actor,
                                choice: UltChoice::Hold,
                                hold_rule: Some(HoldRule::NextTurn),
                                target: None,
                                av: cur_av,
                                wave: cur_wave,
                                turn_seq: cur_seq,
                            });
                        }
                        next_candidates.push(hold_all);
                    }
                }
                Some(DecisionWindow::PlayerTurn {
                    actor,
                    default_kind,
                    alt_kind,
                }) => {
                    any_branched = true;
                    let cur_av = node.sim.peek_landing_av();
                    let cur_wave = node.sim.world.current_wave;
                    let av_bucket = (cur_av * 100.0).round() as i64;
                    let t_idx = node.player_turn_idx;

                    // Branch 1: Follow policy default action.
                    {
                        let mut def_node = node.clone();
                        let prev_av = def_node.sim.world.current_av;
                        let prev_wave = def_node.sim.world.current_wave;
                        if def_node.sim.step(Some(default_kind), None)?.is_some() {
                            def_node.turns_taken += 1;
                            def_node.player_turn_idx += 1;
                            def_node.last_branched_turn = Some((actor.clone(), av_bucket));
                            def_node.last_was_hold = false;
                            def_node.last_was_turn_flip = false;
                            tick_holds_after_step(
                                &mut def_node.sim,
                                &mut def_node.held_rules,
                                Some(actor.as_str()),
                                true,
                                prev_av,
                                prev_wave,
                            );
                            next_candidates.push(def_node);
                        }
                    }

                    // Branch 2: Flip Skill <-> Basic at this turn.
                    {
                        let mut alt_node = node;
                        let prev_av = alt_node.sim.world.current_av;
                        let prev_wave = alt_node.sim.world.current_wave;
                        if alt_node.sim.step(Some(alt_kind), None)?.is_some() {
                            alt_node.turns_taken += 1;
                            alt_node.player_turn_idx += 1;
                            alt_node.last_branched_turn = Some((actor.clone(), av_bucket));
                            alt_node.last_was_hold = false;
                            alt_node.last_was_turn_flip = true;
                            alt_node.turn_flips.push(ActionFlip {
                                turn_idx: t_idx,
                                actor: actor.clone(),
                                av: cur_av,
                                wave: cur_wave,
                                from: action_label(default_kind).to_string(),
                                to: action_label(alt_kind).to_string(),
                            });
                            tick_holds_after_step(
                                &mut alt_node.sim,
                                &mut alt_node.held_rules,
                                Some(actor.as_str()),
                                true,
                                prev_av,
                                prev_wave,
                            );
                            next_candidates.push(alt_node);
                        }
                    }
                }
                None => {
                    // Finished node: keep it in candidates so its final score is checked.
                    next_candidates.push(node);
                }
            }
        }

        if !any_branched || next_candidates.is_empty() {
            break;
        }
        windows_explored += 1;

        // Parallel lookahead rollout for every candidate in the expanded frontier.
        let mut scored = evaluate_frontier_parallel(
            &next_candidates,
            &policies,
            eff_av_budget,
            cfg.max_turns,
            cfg.workers,
            profile,
        )?;
        evaluations += scored.len();

        scored.sort_by(|a, b| {
            compare_rollouts_desc(&a.1, &b.1)
                .then_with(|| {
                    let ta = profile.score_tie_break(&a.3, &a.1);
                    let tb = profile.score_tie_break(&b.3, &b.1);
                    tb.partial_cmp(&ta).unwrap_or(Ordering::Equal)
                })
                .then_with(|| a.0.cmp(&b.0))
        });

        // Track global best and runner-up distinct trajectories across all depths (guaranteed >= baseline).
        // For `runner_up`, prefer a genuinely distinct Hold-only (unflipped) shallow trajectory
        // (<= 3 decisions) or distinct-basin candidate over a same-basin damage twin so post-Beam
        // 2-move + Ult-delay refiners explore an unconstrained neighborhood.
        let ru_rank_tier = |dec: &[UltDecision], flips: &[ActionFlip], best_flips: &[ActionFlip]| -> u8 {
            if flips.is_empty() && dec.len() <= 2 {
                0
            } else if !best_flips.is_empty() && flips.is_empty() {
                1
            } else {
                2
            }
        };
        for (cand_idx, m, sum, sim) in &scored {
            let cand_dec = &next_candidates[*cand_idx].decisions;
            let cand_flips = &next_candidates[*cand_idx].turn_flips;
            if compare_rollouts_desc(m, &best_metrics) == Ordering::Less {
                let prev_best_distinct = is_distinct_beam_path(
                    &best_decisions,
                    &best_turn_flips,
                    &best_metrics,
                    cand_dec,
                    cand_flips,
                    m,
                );
                if prev_best_distinct {
                    let keep_prev = runner_up.as_ref().is_none_or(|ru| {
                        let t_prev = ru_rank_tier(&best_decisions, &best_turn_flips, cand_flips);
                        let t_ru = ru_rank_tier(&ru.decisions, &ru.turn_flips, cand_flips);
                        t_prev.cmp(&t_ru)
                            .then_with(|| compare_rollouts_desc(&best_metrics, &ru.metrics))
                            == Ordering::Less
                    });
                    if keep_prev {
                        runner_up = Some(BeamCandidate {
                            metrics: best_metrics.clone(),
                            summary: best_summary.clone(),
                            sim: best_sim.clone(),
                            decisions: best_decisions.clone(),
                            turn_flips: best_turn_flips.clone(),
                        });
                    }
                } else if runner_up.as_ref().is_some_and(|ru| {
                    !is_distinct_beam_path(
                        &ru.decisions,
                        &ru.turn_flips,
                        &ru.metrics,
                        cand_dec,
                        cand_flips,
                        m,
                    )
                }) {
                    runner_up = None;
                }
                best_metrics = m.clone();
                best_summary = sum.clone();
                best_sim = sim.clone();
                best_decisions = cand_dec.clone();
                best_turn_flips = cand_flips.clone();
            } else if is_distinct_beam_path(
                cand_dec,
                cand_flips,
                m,
                &best_decisions,
                &best_turn_flips,
                &best_metrics,
            ) {
                let beats_ru = runner_up.as_ref().is_none_or(|ru| {
                    let t_cand = ru_rank_tier(cand_dec, cand_flips, &best_turn_flips);
                    let t_ru = ru_rank_tier(&ru.decisions, &ru.turn_flips, &best_turn_flips);
                    t_cand.cmp(&t_ru)
                        .then_with(|| compare_rollouts_desc(m, &ru.metrics))
                        == Ordering::Less
                });
                if beats_ru {
                    runner_up = Some(BeamCandidate {
                        metrics: m.clone(),
                        summary: sum.clone(),
                        sim: sim.clone(),
                        decisions: cand_dec.clone(),
                        turn_flips: cand_flips.clone(),
                    });
                }
            }
        }

        if let Some(cb) = on_window.as_deref_mut() {
            if !cb(windows_explored, joint_step_limit, evaluations, &best_metrics) {
                break;
            }
        }

        // Deduplicate frontier by outcome signature (including W1 clear AV and profile hook),
        // cap identical `(victory, final_av, w1_bucket)` buckets at 2, and cap nodes sharing the
        // same structural basin key `(first_flip_turn, first_hold_actor)` at `(beam_width/2).max(2)`.
        // Reserve diversity slots for Hold, TurnFlip, AnchorHold, and unflipped pure-hold paths.
        let is_anchor_hold = |n: &BeamNode| {
            n.decisions.last().is_some_and(|d| {
                d.choice == UltChoice::Hold
                    && d.hold_rule.as_ref().is_some_and(HoldRule::is_non_trivial)
            })
        };
        let metas: Vec<FrontierMeta> = scored
            .iter()
            .map(|(idx, m, _, _)| {
                let cand = &next_candidates[*idx];
                let w1_bucket = m
                    .wave_clear_avs
                    .first()
                    .map(|v| (v * 10.0).round() as i64)
                    .unwrap_or(-1);
                let av_bucket = (m.victory, (m.final_av * 100.0).round() as i64, w1_bucket);
                let base_key = FrontierKey {
                    victory: m.victory,
                    av_cents: av_bucket.1,
                    w1_bucket,
                    dmg_hundreds: (m.player_damage / 100.0).round() as i64,
                    ult_count: m.ult_count,
                    extra_tag: 0,
                };
                let view = BeamNodeView {
                    sim: &cand.sim,
                    decisions: &cand.decisions,
                    turn_flips: &cand.turn_flips,
                    last_was_hold: cand.last_was_hold,
                    last_was_turn_flip: cand.last_was_turn_flip,
                    turns_taken: cand.turns_taken,
                    player_turn_idx: cand.player_turn_idx,
                };
                let sig = profile.dedup_frontier_key(&view, m, base_key);
                FrontierMeta {
                    sig,
                    av_bucket,
                    basin_key: structural_basin_key(&cand.decisions, &cand.turn_flips),
                    has_flips: !cand.turn_flips.is_empty(),
                    last_was_hold: cand.last_was_hold,
                    last_was_turn_flip: cand.last_was_turn_flip,
                    is_anchor_hold: is_anchor_hold(cand),
                    finished: cand.finished,
                }
            })
            .collect();
        let pruned_positions = prune_frontier_indices(&metas, beam_width, has_infinite_enemy);
        let pruned: Vec<BeamNode> = pruned_positions
            .into_iter()
            .map(|pos| next_candidates[scored[pos].0].clone())
            .collect();
        if pruned.is_empty() {
            break;
        }
        frontier = pruned;
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(BeamSearchResult {
        baseline_metrics,
        best_metrics,
        best_summary,
        best_sim,
        best_decisions,
        best_turn_flips,
        runner_up,
        evaluations,
        windows_explored,
        elapsed_ms,
    })
}

/// A single per-turn Basic <-> Skill flip discovered by `refine_per_action_ea`.
#[derive(Debug, Clone)]
pub struct ActionFlip {
    pub turn_idx: usize,
    pub actor: String,
    pub av: f64,
    pub wave: i32,
    pub from: String,
    pub to: String,
}

pub struct PerActionRefineResult {
    pub best_metrics: RolloutMetrics,
    pub best_summary: BattleSummary,
    pub best_sim: TurnSimulator,
    pub flips: Vec<ActionFlip>,
    pub evaluations: usize,
    pub elapsed_ms: f64,
}

fn infer_default_player_action(sim: &TurnSimulator, actor: &str) -> ActionKind {
    let Some(e) = sim.world.get_entity(actor) else {
        return ActionKind::Basic;
    };
    let want_skill = sim.eval_policy_want_skill(actor, &e.policy, e.policy_index);
    if want_skill && sim.world.can_consume_sp_with_boost(actor, 1) {
        ActionKind::Skill
    } else {
        ActionKind::Basic
    }
}

fn is_controllable_player_avatar(sim: &TurnSimulator, actor: &str) -> bool {
    sim.world.get_entity(actor).is_some_and(|e| {
        !e.is_enemy
            && !e.is_memosprite
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn action_label(k: ActionKind) -> &'static str {
    match k {
        ActionKind::Skill => "战技(E)",
        ActionKind::Basic => "普攻(A)",
        _ => "其他",
    }
}

/// Shared inner helper: drains all ready unheld ultimates at the current simulator state,
/// matching `ult_decisions[*dec_cursor]` when applicable and preserving `pending_targets`
/// across `Hold` decisions.
fn drain_ult_decisions_at_window(
    sim: &mut TurnSimulator,
    ult_decisions: &[UltDecision],
    dec_cursor: &mut usize,
    held_rules: &mut FxHashMap<String, HoldRule>,
    pending_targets: &mut FxHashMap<String, String>,
    profile: &CompositeProfile,
) -> Result<(), String> {
    let mut ult_guard = 0usize;
    while ult_guard < 32 {
        ult_guard += 1;
        let Some(ready_actor) = first_ready_unheld_ult(sim, held_rules, profile) else {
            break;
        };
        if *dec_cursor < ult_decisions.len() && ult_decisions[*dec_cursor].actor == ready_actor {
            let d = &ult_decisions[*dec_cursor];
            *dec_cursor += 1;
            if d.choice == UltChoice::Cast {
                let tgt = d
                    .target
                    .as_ref()
                    .or_else(|| pending_targets.get(&ready_actor))
                    .map(|t| vec![t.clone()]);
                pending_targets.remove(&ready_actor);
                if sim.cast_ultimate(&ready_actor, tgt)? {
                    clear_next_turn_holds(held_rules);
                } else {
                    held_rules.insert(ready_actor, HoldRule::NextTurn);
                }
            } else {
                if let Some(ref pt) = d.target {
                    pending_targets.insert(ready_actor.clone(), pt.clone());
                }
                insert_hold_from_decision(held_rules, ready_actor, Some(d));
            }
        } else {
            let tgt = pending_targets.remove(&ready_actor).map(|t| vec![t]);
            if sim.cast_ultimate(&ready_actor, tgt)? {
                clear_next_turn_holds(held_rules);
            } else {
                held_rules.insert(ready_actor, HoldRule::NextTurn);
            }
        }
    }
    Ok(())
}

/// Unified helper: replay remaining `ult_decisions[dec_cursor..]` (while preserving
/// `pending_targets` across `Hold` decisions and honoring `action_overrides` on subsequent
/// controllable player turns), then finish the battle with `auto_ult = true`.
#[allow(clippy::too_many_arguments)]
pub fn replay_ult_decisions_and_finish(
    csim: &mut TurnSimulator,
    ult_decisions: &[UltDecision],
    mut dec_cursor: usize,
    mut held_rules: FxHashMap<String, HoldRule>,
    mut pending_targets: FxHashMap<String, String>,
    action_overrides: &FxHashMap<usize, ActionKind>,
    mut player_turn_idx: usize,
    mut turns_taken: usize,
    av_budget: f64,
    max_turns: usize,
    profile: &CompositeProfile,
) -> Result<BattleSummary, String> {
    while (dec_cursor < ult_decisions.len() || !held_rules.is_empty()) && turns_taken < max_turns {
        if !has_living_side(csim, true) || !has_living_side(csim, false) {
            break;
        }
        csim.auto_ult = false;
        csim.world.auto_ult = false;
        release_holds_before_step(csim, &mut held_rules);
        drain_ult_decisions_at_window(
            csim,
            ult_decisions,
            &mut dec_cursor,
            &mut held_rules,
            &mut pending_targets,
            profile,
        )?;
        if !has_living_side(csim, true)
            || !has_living_side(csim, false)
            || csim.peek_landing_av() > av_budget + 1e-6
        {
            break;
        }
        let next_actor = csim.peek_next_actor();
        let mut cur_override: Option<ActionKind> = None;
        let mut was_player = false;
        if let Some(ref actor) = next_actor {
            if is_controllable_player_avatar(csim, actor) {
                was_player = true;
                cur_override = action_overrides.get(&player_turn_idx).copied();
                player_turn_idx += 1;
            }
        }
        let prev_av = csim.world.current_av;
        let prev_wave = csim.world.current_wave;
        if csim.step(cur_override, None)?.is_none() {
            break;
        }
        turns_taken += 1;
        tick_holds_after_step(
            csim,
            &mut held_rules,
            next_actor.as_deref(),
            was_player,
            prev_av,
            prev_wave,
        );
    }
    if !pending_targets.is_empty()
        && has_living_side(csim, true)
        && has_living_side(csim, false)
        && csim.peek_landing_av() <= av_budget + 1e-6
    {
        csim.auto_ult = false;
        csim.world.auto_ult = false;
        release_holds_before_step(csim, &mut held_rules);
        cast_ready_ults_with_pending(csim, &mut held_rules, &mut pending_targets, profile)?;
    }
    csim.auto_ult = true;
    csim.world.auto_ult = true;
    let rem_turns = max_turns.saturating_sub(turns_taken).max(1);
    csim.run_until_av(av_budget, rem_turns)
}

/// Parallel coordinate-descent per-action `E <-> A` local refinement on top of a Beam winner.
/// Clones the live `TurnSimulator` right before each controllable player turn, flips `Skill <-> Basic`,
/// replays remaining Beam `ult_decisions`, and evaluates all candidate flips in parallel with
/// Branch & Bound `best_av` early stopping.
pub fn refine_per_action_ea(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    ult_decisions: &[UltDecision],
    initial_best: (RolloutMetrics, BattleSummary, TurnSimulator),
    cfg: &BeamConfig,
    max_rounds: usize,
) -> Result<PerActionRefineResult, String> {
    refine_per_action_ea_with_flips(base_sim, policies, ult_decisions, &[], initial_best, cfg, max_rounds)
}

/// Same as `refine_per_action_ea`, seeding `action_overrides` with `initial_flips` from Joint Beam
/// and also evaluating paired SP-conserving `[Skill->Basic, Basic->Skill]` swaps.
pub fn refine_per_action_ea_with_flips(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    ult_decisions: &[UltDecision],
    initial_flips: &[ActionFlip],
    initial_best: (RolloutMetrics, BattleSummary, TurnSimulator),
    cfg: &BeamConfig,
    max_rounds: usize,
) -> Result<PerActionRefineResult, String> {
    let t0 = Instant::now();
    let (mut best_metrics, mut best_summary, mut best_sim) = initial_best;
    let mut action_overrides: FxHashMap<usize, ActionKind> = FxHashMap::default();
    for f in initial_flips {
        let k = if f.to.contains("普攻") || f.to == "A" {
            ActionKind::Basic
        } else {
            ActionKind::Skill
        };
        action_overrides.insert(f.turn_idx, k);
    }
    let mut flips: Vec<ActionFlip> = Vec::new();
    let mut total_evals = 0usize;

    struct RefineCandidate {
        flips: Vec<(usize, String, f64, i32, ActionKind, ActionKind)>,
        turns_taken: usize,
        dec_cursor: usize,
        held_rules: FxHashMap<String, HoldRule>,
        pending_targets: FxHashMap<String, String>,
        sim: TurnSimulator,
    }

    let profile = cfg.profile.as_ref();
    let has_infinite_enemy = sim_has_infinite_enemy(base_sim);

    for _round in 0..max_rounds.max(1) {
        let mut sim = base_sim.clone();
        sim.auto_ult = false;
        sim.world.auto_ult = false;
        for (name, pol) in policies {
            if let Some(e) = sim.world.get_entity_mut(name) {
                e.policy = pol.clone();
                e.policy_index = 0;
            }
        }
        if !sim.battle_started {
            sim.start_battle(false)?;
        }

        let mut dec_cursor = 0usize;
        let mut held_rules: FxHashMap<String, HoldRule> = FxHashMap::default();
        let mut pending_targets: FxHashMap<String, String> = FxHashMap::default();
        let mut player_turn_idx = 0usize;
        let mut turns_taken = 0usize;
        let mut last_player_turn: Option<(String, i64)> = None;

        let mut candidates: Vec<RefineCandidate> = Vec::new();
        // Recent Skill turns for paired SP-conserving [Skill->Basic, Basic->Skill] swaps.
        let mut recent_skills: Vec<(
            usize,
            String,
            f64,
            i32,
            usize,
            usize,
            FxHashMap<String, HoldRule>,
            FxHashMap<String, String>,
            TurnSimulator,
        )> = Vec::new();

        let replay_budget = if best_metrics.victory && !has_infinite_enemy {
            (best_metrics.final_av + 1.0).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };

        while turns_taken < cfg.max_turns && candidates.len() < 72 {
            if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
                break;
            }
            release_holds_before_step(&mut sim, &mut held_rules);
            if dec_cursor < ult_decisions.len() || !held_rules.is_empty() || !pending_targets.is_empty() {
                sim.auto_ult = false;
                sim.world.auto_ult = false;
                drain_ult_decisions_at_window(
                    &mut sim,
                    ult_decisions,
                    &mut dec_cursor,
                    &mut held_rules,
                    &mut pending_targets,
                    profile,
                )?;
            } else {
                sim.auto_ult = true;
                sim.world.auto_ult = true;
            }

            if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
                break;
            }
            if sim.peek_landing_av() > replay_budget + 1e-6 {
                break;
            }

            let next_actor = sim.peek_next_actor();
            let mut cur_override: Option<ActionKind> = None;
            let mut was_player = false;

            if let Some(ref actor) = next_actor {
                if is_controllable_player_avatar(&sim, actor) {
                    was_player = true;
                    let cur_kind = action_overrides
                        .get(&player_turn_idx)
                        .copied()
                        .unwrap_or_else(|| infer_default_player_action(&sim, actor));
                    cur_override = action_overrides.get(&player_turn_idx).copied();

                    let cur_av = sim.peek_landing_av();
                    let cur_av_bucket = (cur_av * 100.0).round() as i64;
                    let cur_wave = sim.world.current_wave;
                    let same_micro_step = is_micro_step_turn(
                        &sim,
                        actor,
                        cur_av_bucket,
                        last_player_turn.as_ref(),
                        profile,
                    );
                    if !same_micro_step {
                        let can_skill = sim.world.can_consume_sp_with_boost(actor, 1);
                        let alt_kind = match cur_kind {
                            ActionKind::Skill => Some(ActionKind::Basic),
                            ActionKind::Basic if can_skill => Some(ActionKind::Skill),
                            _ => None,
                        };
                        if let Some(alt) = alt_kind {
                            candidates.push(RefineCandidate {
                                flips: vec![(
                                    player_turn_idx,
                                    actor.clone(),
                                    cur_av,
                                    cur_wave,
                                    cur_kind,
                                    alt,
                                )],
                                turns_taken,
                                dec_cursor,
                                held_rules: held_rules.clone(),
                                pending_targets: pending_targets.clone(),
                                sim: sim.clone(),
                            });
                        }
                        if cur_kind == ActionKind::Skill {
                            recent_skills.push((
                                player_turn_idx,
                                actor.clone(),
                                cur_av,
                                cur_wave,
                                turns_taken,
                                dec_cursor,
                                held_rules.clone(),
                                pending_targets.clone(),
                                sim.clone(),
                            ));
                            if recent_skills.len() > 3 {
                                recent_skills.remove(0);
                            }
                        } else if cur_kind == ActionKind::Basic {
                            for (
                                s_idx,
                                s_actor,
                                s_av,
                                s_wave,
                                s_tdone,
                                s_dec,
                                s_held,
                                s_pending,
                                s_sim,
                            ) in recent_skills.iter().rev().take(2)
                            {
                                if candidates.len() >= 72 {
                                    break;
                                }
                                candidates.push(RefineCandidate {
                                    flips: vec![
                                        (
                                            *s_idx,
                                            s_actor.clone(),
                                            *s_av,
                                            *s_wave,
                                            ActionKind::Skill,
                                            ActionKind::Basic,
                                        ),
                                        (
                                            player_turn_idx,
                                            actor.clone(),
                                            cur_av,
                                            cur_wave,
                                            ActionKind::Basic,
                                            ActionKind::Skill,
                                        ),
                                    ],
                                    turns_taken: *s_tdone,
                                    dec_cursor: *s_dec,
                                    held_rules: s_held.clone(),
                                    pending_targets: s_pending.clone(),
                                    sim: s_sim.clone(),
                                });
                            }
                        }
                    }
                    last_player_turn = Some((actor.clone(), cur_av_bucket));
                    player_turn_idx += 1;
                }
            }

            let prev_av = sim.world.current_av;
            let prev_wave = sim.world.current_wave;
            if sim.step(cur_override, None)?.is_none() {
                break;
            }
            turns_taken += 1;
            tick_holds_after_step(
                &mut sim,
                &mut held_rules,
                next_actor.as_deref(),
                was_player,
                prev_av,
                prev_wave,
            );
        }

        if candidates.is_empty() {
            break;
        }

        let init_cut = upper_bound_av_cutoff(&best_metrics, cfg.av_budget, has_infinite_enemy);
        let cutoff_bits = AtomicU64::new(init_cut.to_bits());
        let n_jobs = cfg.workers.max(1).min(candidates.len());
        let work_queue = Mutex::new(candidates);
        let scored: Mutex<
            Vec<(
                Vec<(usize, String, f64, i32, ActionKind, ActionKind)>,
                RolloutMetrics,
                BattleSummary,
                TurnSimulator,
            )>,
        > = Mutex::new(Vec::new());
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let overrides_ref = &action_overrides;

        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let work_queue = &work_queue;
                let scored = &scored;
                let first_err = &first_err;
                let cutoff_bits = &cutoff_bits;
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let item = { work_queue.lock().unwrap().pop() };
                        let Some(cand) = item else {
                            break;
                        };
                        let t_s = Instant::now();
                        let (t_idx, ref actor, _, _, _, alt_k) = cand.flips[0];
                        let mut csim = cand.sim;
                        let mut c_held_rules = cand.held_rules;
                        csim.auto_ult = false;
                        csim.world.auto_ult = false;
                        let prev_av = csim.world.current_av;
                        let prev_wave = csim.world.current_wave;
                        if let Err(e) = csim.step(Some(alt_k), None) {
                            let mut eg = first_err.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(e);
                            }
                            break;
                        }
                        tick_holds_after_step(
                            &mut csim,
                            &mut c_held_rules,
                            Some(actor.as_str()),
                            true,
                            prev_av,
                            prev_wave,
                        );
                        let mut merged_overrides = overrides_ref.clone();
                        for f in cand.flips.iter().skip(1) {
                            merged_overrides.insert(f.0, f.5);
                        }
                        let dyn_budget = if has_infinite_enemy {
                            cfg.av_budget
                        } else {
                            f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                .min(cfg.av_budget)
                        };
                        match replay_ult_decisions_and_finish(
                            &mut csim,
                            ult_decisions,
                            cand.dec_cursor,
                            c_held_rules,
                            cand.pending_targets,
                            &merged_overrides,
                            t_idx + 1,
                            cand.turns_taken + 1,
                            dyn_budget,
                            cfg.max_turns,
                            profile,
                        ) {
                            Ok(sum) => {
                                if sum.victory && !has_infinite_enemy {
                                    let nc = (sum.final_av + 0.05).min(cfg.av_budget);
                                    let prev =
                                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed));
                                    if nc < prev {
                                        cutoff_bits.store(nc.to_bits(), AtomicOrdering::Relaxed);
                                    }
                                }
                                let ems = t_s.elapsed().as_secs_f64() * 1000.0;
                                let m = collect_metrics(&csim, &sum, policies.to_vec(), ems);
                                scored.lock().unwrap().push((cand.flips, m, sum, csim));
                            }
                            Err(e) => {
                                let mut eg = first_err.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(e);
                                }
                                break;
                            }
                        }
                    })
                    .expect("spawn refine worker");
            }
        });

        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }

        let mut results = scored.into_inner().unwrap();
        total_evals += results.len();
        results.sort_by(|a, b| compare_rollouts_desc(&a.1, &b.1));

        let Some((cand_flips, m, sum, csim)) = results.into_iter().next() else {
            break;
        };

        if compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
            for (t_idx, actor, av, wave, orig_k, alt_k) in cand_flips {
                action_overrides.insert(t_idx, alt_k);
                flips.push(ActionFlip {
                    turn_idx: t_idx,
                    actor,
                    av,
                    wave,
                    from: action_label(orig_k).to_string(),
                    to: action_label(alt_k).to_string(),
                });
            }
            best_metrics = m;
            best_summary = sum;
            best_sim = csim;
        } else {
            break;
        }
    }

    Ok(PerActionRefineResult {
        best_metrics,
        best_summary,
        best_sim,
        flips,
        evaluations: total_evals,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// 2-move nearby-pair lookahead search:
/// Evaluates pairs of nearby controllable player turn flips `(t_i, t_j)` within a 4-turn
/// sliding window in parallel with dynamic `best_av` cutoff and optional wall-clock deadline.
pub fn refine_two_move_lookahead(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    ult_decisions: &[UltDecision],
    initial_flips: &[ActionFlip],
    initial_best: (RolloutMetrics, BattleSummary, TurnSimulator),
    cfg: &BeamConfig,
    deadline: Option<Instant>,
) -> Result<PerActionRefineResult, String> {
    let t0 = Instant::now();
    let (mut best_metrics, mut best_summary, mut best_sim) = initial_best;
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(PerActionRefineResult {
            best_metrics,
            best_summary,
            best_sim,
            flips: Vec::new(),
            evaluations: 0,
            elapsed_ms: 0.0,
        });
    }

    let mut action_overrides: FxHashMap<usize, ActionKind> = FxHashMap::default();
    for f in initial_flips {
        let k = if f.to.contains("普攻") || f.to == "A" {
            ActionKind::Basic
        } else {
            ActionKind::Skill
        };
        action_overrides.insert(f.turn_idx, k);
    }

    let mut sim = base_sim.clone();
    sim.auto_ult = false;
    sim.world.auto_ult = false;
    for (name, pol) in policies {
        if let Some(e) = sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    if !sim.battle_started {
        sim.start_battle(false)?;
    }

    struct TurnSnap {
        turn_idx: usize,
        actor: String,
        av: f64,
        wave: i32,
        orig_k: ActionKind,
        alt_k: ActionKind,
        turns_taken: usize,
        dec_cursor: usize,
        held_rules: FxHashMap<String, HoldRule>,
        pending_targets: FxHashMap<String, String>,
        sim: TurnSimulator,
    }

    let profile = cfg.profile.as_ref();
    let has_infinite_enemy = sim_has_infinite_enemy(base_sim);
    let mut snaps: Vec<TurnSnap> = Vec::new();
    let mut dec_cursor = 0usize;
    let mut held_rules: FxHashMap<String, HoldRule> = FxHashMap::default();
    let mut pending_targets: FxHashMap<String, String> = FxHashMap::default();
    let mut player_turn_idx = 0usize;
    let mut turns_taken = 0usize;
    let mut last_player_turn: Option<(String, i64)> = None;
    let replay_budget = if best_metrics.victory && !has_infinite_enemy {
        (best_metrics.final_av + 1.0).min(cfg.av_budget)
    } else {
        cfg.av_budget
    };

    let max_snaps = if cfg.av_budget >= 350.0 { 56 } else { 36 };
    let max_pair_jobs = if cfg.av_budget >= 350.0 { 224 } else { 96 };
    while turns_taken < cfg.max_turns && snaps.len() < max_snaps {
        if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
            break;
        }
        release_holds_before_step(&mut sim, &mut held_rules);
        if dec_cursor < ult_decisions.len() || !held_rules.is_empty() || !pending_targets.is_empty() {
            sim.auto_ult = false;
            sim.world.auto_ult = false;
            drain_ult_decisions_at_window(
                &mut sim,
                ult_decisions,
                &mut dec_cursor,
                &mut held_rules,
                &mut pending_targets,
                profile,
            )?;
        } else {
            sim.auto_ult = true;
            sim.world.auto_ult = true;
        }
        if !has_living_side(&sim, true)
            || !has_living_side(&sim, false)
            || sim.peek_landing_av() > replay_budget + 1e-6
        {
            break;
        }
        let next_actor = sim.peek_next_actor();
        let mut cur_override: Option<ActionKind> = None;
        let mut was_player = false;
        if let Some(ref actor) = next_actor {
            if is_controllable_player_avatar(&sim, actor) {
                was_player = true;
                let cur_kind = action_overrides
                    .get(&player_turn_idx)
                    .copied()
                    .unwrap_or_else(|| infer_default_player_action(&sim, actor));
                cur_override = action_overrides.get(&player_turn_idx).copied();
                let cur_av = sim.peek_landing_av();
                let cur_av_bucket = (cur_av * 100.0).round() as i64;
                let same_micro_step = is_micro_step_turn(
                    &sim,
                    actor,
                    cur_av_bucket,
                    last_player_turn.as_ref(),
                    profile,
                );
                if !same_micro_step {
                    let alt_kind = match cur_kind {
                        ActionKind::Skill => Some(ActionKind::Basic),
                        ActionKind::Basic => Some(ActionKind::Skill),
                        _ => None,
                    };
                    if let Some(alt_k) = alt_kind {
                        snaps.push(TurnSnap {
                            turn_idx: player_turn_idx,
                            actor: actor.clone(),
                            av: cur_av,
                            wave: sim.world.current_wave,
                            orig_k: cur_kind,
                            alt_k,
                            turns_taken,
                            dec_cursor,
                            held_rules: held_rules.clone(),
                            pending_targets: pending_targets.clone(),
                            sim: sim.clone(),
                        });
                    }
                }
                last_player_turn = Some((actor.clone(), cur_av_bucket));
                player_turn_idx += 1;
            }
        }
        let prev_av = sim.world.current_av;
        let prev_wave = sim.world.current_wave;
        if sim.step(cur_override, None)?.is_none() {
            break;
        }
        turns_taken += 1;
        tick_holds_after_step(
            &mut sim,
            &mut held_rules,
            next_actor.as_deref(),
            was_player,
            prev_av,
            prev_wave,
        );
    }

    // Build owned pair jobs (TurnSimulator is Send, not Sync).
    struct PairJob {
        i: usize,
        j: usize,
        si_turn_idx: usize,
        si_actor: String,
        si_alt_k: ActionKind,
        si_turns_taken: usize,
        si_dec_cursor: usize,
        si_held_rules: FxHashMap<String, HoldRule>,
        si_pending_targets: FxHashMap<String, String>,
        si_sim: TurnSimulator,
        sj_turn_idx: usize,
        sj_alt_k: ActionKind,
    }
    let mut pair_jobs: Vec<PairJob> = Vec::new();
    for i in 0..snaps.len() {
        for j in (i + 1)..=(i + 4).min(snaps.len().saturating_sub(1)) {
            if pair_jobs.len() >= max_pair_jobs {
                break;
            }
            let si = &snaps[i];
            let sj = &snaps[j];
            pair_jobs.push(PairJob {
                i,
                j,
                si_turn_idx: si.turn_idx,
                si_actor: si.actor.clone(),
                si_alt_k: si.alt_k,
                si_turns_taken: si.turns_taken,
                si_dec_cursor: si.dec_cursor,
                si_held_rules: si.held_rules.clone(),
                si_pending_targets: si.pending_targets.clone(),
                si_sim: si.sim.clone(),
                sj_turn_idx: sj.turn_idx,
                sj_alt_k: sj.alt_k,
            });
        }
        if pair_jobs.len() >= max_pair_jobs {
            break;
        }
    }

    if pair_jobs.is_empty() {
        return Ok(PerActionRefineResult {
            best_metrics,
            best_summary,
            best_sim,
            flips: Vec::new(),
            evaluations: 0,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let init_cut = upper_bound_av_cutoff(&best_metrics, cfg.av_budget, has_infinite_enemy);
    let cutoff_bits = AtomicU64::new(init_cut.to_bits());
    let n_jobs = cfg.workers.max(1).min(pair_jobs.len());
    let work_queue = Mutex::new(pair_jobs);
    let scored: Mutex<Vec<(usize, usize, RolloutMetrics, BattleSummary, TurnSimulator)>> =
        Mutex::new(Vec::new());
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let overrides_ref = &action_overrides;

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let work_queue = &work_queue;
            let scored = &scored;
            let first_err = &first_err;
            let cutoff_bits = &cutoff_bits;
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some()
                        || deadline.is_some_and(|d| Instant::now() >= d)
                    {
                        break;
                    }
                    let Some(job) = ({ work_queue.lock().unwrap().pop() }) else {
                        break;
                    };
                    let t_s = Instant::now();
                    let mut csim = job.si_sim;
                    let mut c_held = job.si_held_rules;
                    csim.auto_ult = false;
                    csim.world.auto_ult = false;
                    let prev_av = csim.world.current_av;
                    let prev_wave = csim.world.current_wave;
                    if let Err(e) = csim.step(Some(job.si_alt_k), None) {
                        let mut eg = first_err.lock().unwrap();
                        if eg.is_none() {
                            *eg = Some(e);
                        }
                        break;
                    }
                    tick_holds_after_step(
                        &mut csim,
                        &mut c_held,
                        Some(job.si_actor.as_str()),
                        true,
                        prev_av,
                        prev_wave,
                    );
                    let mut merged = overrides_ref.clone();
                    merged.insert(job.sj_turn_idx, job.sj_alt_k);
                    let dyn_budget = if has_infinite_enemy {
                        cfg.av_budget
                    } else {
                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                            .min(cfg.av_budget)
                    };
                    match replay_ult_decisions_and_finish(
                        &mut csim,
                        ult_decisions,
                        job.si_dec_cursor,
                        c_held,
                        job.si_pending_targets,
                        &merged,
                        job.si_turn_idx + 1,
                        job.si_turns_taken + 1,
                        dyn_budget,
                        cfg.max_turns,
                        profile,
                    ) {
                        Ok(sum) => {
                            if sum.victory && !has_infinite_enemy {
                                let nc = (sum.final_av + 0.05).min(cfg.av_budget);
                                let prev =
                                    f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed));
                                if nc < prev {
                                    cutoff_bits.store(nc.to_bits(), AtomicOrdering::Relaxed);
                                }
                            }
                            let ems = t_s.elapsed().as_secs_f64() * 1000.0;
                            let m = collect_metrics(&csim, &sum, policies.to_vec(), ems);
                            scored.lock().unwrap().push((job.i, job.j, m, sum, csim));
                        }
                        Err(e) => {
                            let mut eg = first_err.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(e);
                            }
                            break;
                        }
                    }
                })
                .expect("spawn 2-move lookahead worker");
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    let mut results = scored.into_inner().unwrap();
    let evals = results.len();
    results.sort_by(|a, b| compare_rollouts_desc(&a.2, &b.2));

    let mut flips = Vec::new();
    if let Some((i, j, m, sum, csim)) = results.into_iter().next() {
        if compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
            for idx in [i, j] {
                let sn = &snaps[idx];
                flips.push(ActionFlip {
                    turn_idx: sn.turn_idx,
                    actor: sn.actor.clone(),
                    av: sn.av,
                    wave: sn.wave,
                    from: action_label(sn.orig_k).to_string(),
                    to: action_label(sn.alt_k).to_string(),
                });
            }
            best_metrics = m;
            best_summary = sum;
            best_sim = csim;
        }
    }

    Ok(PerActionRefineResult {
        best_metrics,
        best_summary,
        best_sim,
        flips,
        evaluations: evals,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

pub struct UltDelayRefineResult {
    pub best_metrics: RolloutMetrics,
    pub best_summary: BattleSummary,
    pub best_sim: TurnSimulator,
    pub added_holds: Vec<UltDecision>,
    pub evaluations: usize,
    pub elapsed_ms: f64,
}

#[derive(Clone)]
struct UltDelayJob {
    job_id: usize,
    actor: String,
    rule: HoldRule,
    pending_target: Option<String>,
    av: f64,
    wave: i32,
    turn_seq: usize,
    replace_dec_idx: Option<usize>,
    next_dec_cursor: usize,
    player_turn_idx: usize,
    turns_taken: usize,
    held_rules: FxHashMap<String, HoldRule>,
    pending_targets: FxHashMap<String, String>,
    sim: TurnSimulator,
}

struct ScoredUltDelayJob {
    job_id: usize,
    dec: UltDecision,
    replace_dec_idx: Option<usize>,
    metrics: RolloutMetrics,
    summary: BattleSummary,
    sim: TurnSimulator,
}

#[allow(clippy::too_many_arguments)]
fn collect_ult_delay_jobs(
    start_sim: TurnSimulator,
    cur_decisions: &[UltDecision],
    mut dec_cursor: usize,
    mut held_rules: FxHashMap<String, HoldRule>,
    mut pending_targets: FxHashMap<String, String>,
    action_overrides: &FxHashMap<usize, ActionKind>,
    mut player_turn_idx: usize,
    mut turns_taken: usize,
    replay_budget: f64,
    cfg: &BeamConfig,
    exclude_actor: Option<&str>,
    max_jobs: usize,
    only_job_ids: Option<&FxHashSet<usize>>,
) -> Result<Vec<UltDelayJob>, String> {
    let profile = cfg.profile.as_ref();
    let mut sim = start_sim;
    let mut ults_seen = 0usize;
    let mut next_job_id = 0usize;
    let mut jobs: Vec<UltDelayJob> = Vec::new();

    while turns_taken < cfg.max_turns && ults_seen < 24 && next_job_id < max_jobs {
        if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
            break;
        }
        release_holds_before_step(&mut sim, &mut held_rules);
        let mut ult_guard = 0usize;
        while ult_guard < 32 && ults_seen < 24 && next_job_id < max_jobs {
            ult_guard += 1;
            let Some(ready_actor) = first_ready_unheld_ult(&sim, &held_rules, profile) else {
                break;
            };
            let mut should_cast = true;
            let mut explicit_tgt: Option<String> = None;
            let mut hold_dec: Option<UltDecision> = None;
            let mut matched_dec_idx: Option<usize> = None;
            if dec_cursor < cur_decisions.len() && cur_decisions[dec_cursor].actor == ready_actor {
                let d = &cur_decisions[dec_cursor];
                matched_dec_idx = Some(dec_cursor);
                should_cast = d.choice == UltChoice::Cast;
                explicit_tgt = d.target.clone();
                hold_dec = Some(d.clone());
                dec_cursor += 1;
            }

            if should_cast {
                ults_seen += 1;
                if exclude_actor != Some(ready_actor.as_str()) {
                    let cur_av = sim.world.current_av;
                    let cur_wave = sim.world.current_wave;
                    let cur_seq = sim.turn_log.len();
                    let next_actor_now = sim.peek_next_actor();
                    let upcoming = upcoming_allies_by_av(&sim, &ready_actor);
                    let is_friend_sel = has_friend_select_ult(&sim, &ready_actor);

                    let mut cand_rules: Vec<(HoldRule, Option<String>)> =
                        vec![(HoldRule::NextTurn, None)];
                    if let Some(tgt) = upcoming.first() {
                        if next_actor_now.as_deref() != Some(tgt.as_str()) {
                            cand_rules.push((
                                HoldRule::UntilBeforeActorTurn {
                                    target_actor: tgt.clone(),
                                    remaining_player_turns: 4,
                                },
                                None,
                            ));
                        }
                        cand_rules.push((
                            HoldRule::UntilAfterActorTurn {
                                target_actor: tgt.clone(),
                                remaining_target_turns: 1,
                                remaining_player_turns: 4,
                            },
                            if is_friend_sel {
                                Some(tgt.clone())
                            } else {
                                None
                            },
                        ));
                    }
                    if cfg.priors.self_aa_on_ult_actors.contains(&ready_actor) {
                        let dist_rem = sim
                            .world
                            .get_entity(&ready_actor)
                            .map(|e| e.distance_remaining)
                            .unwrap_or(10000.0);
                        if dist_rem < 9000.0 {
                            cand_rules.push((
                                HoldRule::UntilAfterActorTurn {
                                    target_actor: ready_actor.clone(),
                                    remaining_target_turns: 1,
                                    remaining_player_turns: 4,
                                },
                                None,
                            ));
                        }
                    }
                    if ults_seen <= 8
                        || is_friend_sel
                        || cfg.priors.team_aa_on_ult_actors.contains(&ready_actor)
                    {
                        if let Some(tgt2) = upcoming.get(1) {
                            cand_rules.push((
                                HoldRule::UntilAfterActorTurn {
                                    target_actor: tgt2.clone(),
                                    remaining_target_turns: 1,
                                    remaining_player_turns: 5,
                                },
                                if is_friend_sel {
                                    Some(tgt2.clone())
                                } else {
                                    None
                                },
                            ));
                        }
                    }
                    if cfg.priors.team_aa_on_ult_actors.contains(&ready_actor) {
                        if let Some(tgt1) = upcoming.first() {
                            cand_rules.push((
                                HoldRule::UntilAfterActorTurn {
                                    target_actor: tgt1.clone(),
                                    remaining_target_turns: 2,
                                    remaining_player_turns: 6,
                                },
                                None,
                            ));
                        }
                    }
                    if is_friend_sel || cfg.priors.team_aa_on_ult_actors.contains(&ready_actor) {
                        for (st_actor, st_uid) in active_transform_states(&sim, &ready_actor) {
                            cand_rules.push((
                                HoldRule::UntilStateEnd {
                                    target_actor: st_actor.clone(),
                                    modifier_uid: st_uid,
                                    remaining_player_turns: 16,
                                },
                                if is_friend_sel { Some(st_actor) } else { None },
                            ));
                        }
                    }
                    if sim.world.pending_wave_count > 0 {
                        cand_rules.push((
                            HoldRule::UntilNextWave {
                                start_wave: cur_wave,
                            },
                            None,
                        ));
                    }
                    for item in profile.priority_hold_rules(&sim, &ready_actor, &upcoming) {
                        if !cand_rules.contains(&item) {
                            cand_rules.push(item);
                        }
                    }

                    for (rule, pending_target) in cand_rules {
                        if next_job_id >= max_jobs {
                            break;
                        }
                        let jid = next_job_id;
                        next_job_id += 1;
                        if only_job_ids.is_none_or(|wanted| wanted.contains(&jid)) {
                            jobs.push(UltDelayJob {
                                job_id: jid,
                                actor: ready_actor.clone(),
                                rule,
                                pending_target,
                                av: cur_av,
                                wave: cur_wave,
                                turn_seq: cur_seq,
                                replace_dec_idx: matched_dec_idx,
                                next_dec_cursor: dec_cursor,
                                player_turn_idx,
                                turns_taken,
                                held_rules: held_rules.clone(),
                                pending_targets: pending_targets.clone(),
                                sim: sim.clone(),
                            });
                        }
                    }
                }

                let tgt_arg = explicit_tgt
                    .or_else(|| pending_targets.get(&ready_actor).cloned())
                    .map(|t| vec![t]);
                pending_targets.remove(&ready_actor);
                if sim.cast_ultimate(&ready_actor, tgt_arg)? {
                    clear_next_turn_holds(&mut held_rules);
                } else {
                    held_rules.insert(ready_actor, HoldRule::NextTurn);
                }
            } else {
                if let Some(ref pt) = hold_dec.as_ref().and_then(|d| d.target.as_ref()) {
                    pending_targets.insert(ready_actor.clone(), (*pt).clone());
                }
                insert_hold_from_decision(&mut held_rules, ready_actor, hold_dec.as_ref());
            }
        }

        if !has_living_side(&sim, true)
            || !has_living_side(&sim, false)
            || sim.peek_landing_av() > replay_budget + 1e-6
        {
            break;
        }
        let next_actor = sim.peek_next_actor();
        let mut cur_override: Option<ActionKind> = None;
        let mut was_player = false;
        if let Some(ref actor) = next_actor {
            if is_controllable_player_avatar(&sim, actor) {
                was_player = true;
                cur_override = action_overrides.get(&player_turn_idx).copied();
                player_turn_idx += 1;
            }
        }
        let prev_av = sim.world.current_av;
        let prev_wave = sim.world.current_wave;
        if sim.step(cur_override, None)?.is_none() {
            break;
        }
        turns_taken += 1;
        tick_holds_after_step(
            &mut sim,
            &mut held_rules,
            next_actor.as_deref(),
            was_player,
            prev_av,
            prev_wave,
        );
    }

    Ok(jobs)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_ult_delay_jobs(
    jobs: Vec<UltDelayJob>,
    cur_decisions: &[UltDecision],
    action_overrides: &FxHashMap<usize, ActionKind>,
    policies: &[(String, String)],
    cfg: &BeamConfig,
    best_metrics: &RolloutMetrics,
    deadline: Option<Instant>,
) -> Result<Vec<ScoredUltDelayJob>, String> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let profile = cfg.profile.as_ref();
    let has_infinite_enemy = jobs
        .first()
        .is_some_and(|j| sim_has_infinite_enemy(&j.sim));
    let init_cut = upper_bound_av_cutoff(best_metrics, cfg.av_budget, has_infinite_enemy);
    let cutoff_bits = AtomicU64::new(init_cut.to_bits());
    let n_jobs = cfg.workers.max(1).min(jobs.len());
    let work_queue = Mutex::new(jobs);
    let scored: Mutex<Vec<ScoredUltDelayJob>> = Mutex::new(Vec::new());
    let first_err: Mutex<Option<String>> = Mutex::new(None);

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let work_queue = &work_queue;
            let scored = &scored;
            let first_err = &first_err;
            let cutoff_bits = &cutoff_bits;
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some()
                        || deadline.is_some_and(|d| Instant::now() >= d)
                    {
                        break;
                    }
                    let Some(job) = ({ work_queue.lock().unwrap().pop() }) else {
                        break;
                    };
                    let t_s = Instant::now();
                    let mut csim = job.sim;
                    let mut c_held = job.held_rules;
                    c_held.insert(job.actor.clone(), job.rule.clone());
                    let mut c_pending = job.pending_targets;
                    if let Some(ref pt) = job.pending_target {
                        c_pending.insert(job.actor.clone(), pt.clone());
                    }
                    let dyn_budget = if has_infinite_enemy {
                        cfg.av_budget
                    } else {
                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed)).min(cfg.av_budget)
                    };
                    match replay_ult_decisions_and_finish(
                        &mut csim,
                        cur_decisions,
                        job.next_dec_cursor,
                        c_held,
                        c_pending,
                        action_overrides,
                        job.player_turn_idx,
                        job.turns_taken,
                        dyn_budget,
                        cfg.max_turns,
                        profile,
                    ) {
                        Ok(sum) => {
                            if sum.victory && !has_infinite_enemy {
                                let nc = (sum.final_av + 0.05).min(cfg.av_budget);
                                let prev = f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed));
                                if nc < prev {
                                    cutoff_bits.store(nc.to_bits(), AtomicOrdering::Relaxed);
                                }
                            }
                            let ems = t_s.elapsed().as_secs_f64() * 1000.0;
                            let m = collect_metrics(&csim, &sum, policies.to_vec(), ems);
                            let dec = UltDecision {
                                actor: job.actor,
                                choice: UltChoice::Hold,
                                hold_rule: Some(job.rule),
                                target: job.pending_target,
                                av: job.av,
                                wave: job.wave,
                                turn_seq: job.turn_seq,
                            };
                            scored.lock().unwrap().push(ScoredUltDelayJob {
                                job_id: job.job_id,
                                dec,
                                replace_dec_idx: job.replace_dec_idx,
                                metrics: m,
                                summary: sum,
                                sim: csim,
                            });
                        }
                        Err(e) => {
                            let mut eg = first_err.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(e);
                            }
                            break;
                        }
                    }
                })
                .expect("spawn ult delay refine worker");
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }

    let mut results = scored.into_inner().unwrap();
    results.sort_by(|a, b| {
        compare_rollouts_desc(&a.metrics, &b.metrics).then_with(|| a.job_id.cmp(&b.job_id))
    });
    Ok(results)
}

/// Scans the post-Beam timeline for each cast Ultimate before final `FriendSelect` assignment
/// and tests delaying each one via `NextTurn`, `UntilBeforeActorTurn`, `UntilAfterActorTurn`,
/// and `UntilNextWave` in parallel with dynamic `best_av` cutoff and optional deadline.
/// When single-step holds plateau, runs a bounded paired 2-Ult LNS pass over top near-miss holds.
pub fn refine_ult_delays(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    ult_decisions: &[UltDecision],
    initial_flips: &[ActionFlip],
    initial_best: (RolloutMetrics, BattleSummary, TurnSimulator),
    cfg: &BeamConfig,
    deadline: Option<Instant>,
) -> Result<UltDelayRefineResult, String> {
    let t0 = Instant::now();
    let (mut best_metrics, mut best_summary, mut best_sim) = initial_best;
    let mut added_holds: Vec<UltDecision> = Vec::new();
    let mut total_evals = 0usize;

    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Ok(UltDelayRefineResult {
            best_metrics,
            best_summary,
            best_sim,
            added_holds,
            evaluations: 0,
            elapsed_ms: 0.0,
        });
    }

    let mut action_overrides: FxHashMap<usize, ActionKind> = FxHashMap::default();
    for f in initial_flips {
        let k = if f.to.contains("普攻") || f.to == "A" {
            ActionKind::Basic
        } else {
            ActionKind::Skill
        };
        action_overrides.insert(f.turn_idx, k);
    }
    let mut cur_decisions = ult_decisions.to_vec();

    let init_replay_sim = || -> Result<TurnSimulator, String> {
        let mut sim = base_sim.clone();
        sim.auto_ult = false;
        sim.world.auto_ult = false;
        for (name, pol) in policies {
            if let Some(e) = sim.world.get_entity_mut(name) {
                e.policy = pol.clone();
                e.policy_index = 0;
            }
        }
        if !sim.battle_started {
            sim.start_battle(false)?;
        }
        Ok(sim)
    };

    for _round in 0..2 {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        let sim = init_replay_sim()?;
        let replay_budget = if best_metrics.victory {
            (best_metrics.final_av + 1.0).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };

        let jobs = collect_ult_delay_jobs(
            sim,
            &cur_decisions,
            0,
            FxHashMap::default(),
            FxHashMap::default(),
            &action_overrides,
            0,
            0,
            replay_budget,
            cfg,
            None,
            96,
            None,
        )?;
        if jobs.is_empty() {
            break;
        }

        let results = evaluate_ult_delay_jobs(
            jobs,
            &cur_decisions,
            &action_overrides,
            policies,
            cfg,
            &best_metrics,
            deadline,
        )?;
        total_evals += results.len();

        let Some(top) = results.first() else {
            break;
        };

        if compare_rollouts_desc(&top.metrics, &best_metrics) == Ordering::Less {
            let win_dec = top.dec.clone();
            let replace_idx = top.replace_dec_idx;
            let m = top.metrics.clone();
            let sum = top.summary.clone();
            let csim = top.sim.clone();
            if let Some(idx) = replace_idx {
                if idx < cur_decisions.len() {
                    cur_decisions[idx] = win_dec.clone();
                } else {
                    cur_decisions.push(win_dec.clone());
                }
            } else {
                cur_decisions.push(win_dec.clone());
            }
            added_holds.push(win_dec);
            best_metrics = m;
            best_summary = sum;
            best_sim = csim;
        } else {
            // Single-step plateau reached: try paired 2-Ult LNS from top K=4 near-miss holds.
            if deadline.is_none_or(|d| Instant::now() < d) {
                let extra_pairs = cfg.profile.extra_lns_pairs(&best_sim);
                let preferred_first_actors: FxHashSet<&str> =
                    extra_pairs.iter().map(|(a, _)| a.as_str()).collect();
                let mut seen_keys: FxHashSet<(String, u8)> = FxHashSet::default();
                let mut near_miss_ids: Vec<usize> = Vec::new();
                for prefer_priority in [true, false] {
                    if prefer_priority && preferred_first_actors.is_empty() {
                        continue;
                    }
                    for prefer_non_trivial in [true, false] {
                        for s in &results {
                            if near_miss_ids.len() >= 4 {
                                break;
                            }
                            if prefer_priority
                                && !preferred_first_actors.contains(s.dec.actor.as_str())
                            {
                                continue;
                            }
                            let Some(ref rule) = s.dec.hold_rule else {
                                continue;
                            };
                            let disc = rule.discriminant();
                            let is_non_trivial = rule.is_non_trivial();
                            if is_non_trivial != prefer_non_trivial {
                                continue;
                            }
                            if best_metrics.victory {
                                if !s.metrics.victory
                                    || s.metrics.final_av > best_metrics.final_av + 30.0
                                {
                                    continue;
                                }
                            } else if s.metrics.final_av > best_metrics.final_av + 30.0 {
                                continue;
                            }
                            if seen_keys.insert((s.dec.actor.clone(), disc)) {
                                near_miss_ids.push(s.job_id);
                            }
                        }
                    }
                }
                if !near_miss_ids.is_empty() {
                    let wanted: FxHashSet<usize> = near_miss_ids.iter().copied().collect();
                    let snap_sim = init_replay_sim()?;
                    let h1_snaps = collect_ult_delay_jobs(
                        snap_sim,
                        &cur_decisions,
                        0,
                        FxHashMap::default(),
                        FxHashMap::default(),
                        &action_overrides,
                        0,
                        0,
                        replay_budget,
                        cfg,
                        None,
                        96,
                        Some(&wanted),
                    )?;

                    let mut paired_jobs: Vec<UltDelayJob> = Vec::new();
                    let mut paired_h1_meta: Vec<(UltDecision, Option<usize>)> = Vec::new();
                    let lns_budget = (best_metrics.final_av + 30.0).min(cfg.av_budget);

                    for h1 in h1_snaps {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            break;
                        }
                        let h1_dec = UltDecision {
                            actor: h1.actor.clone(),
                            choice: UltChoice::Hold,
                            hold_rule: Some(h1.rule.clone()),
                            target: h1.pending_target.clone(),
                            av: h1.av,
                            wave: h1.wave,
                            turn_seq: h1.turn_seq,
                        };
                        let mut h1_held = h1.held_rules;
                        h1_held.insert(h1.actor.clone(), h1.rule);
                        let mut h1_pending = h1.pending_targets;
                        if let Some(pt) = h1.pending_target {
                            h1_pending.insert(h1.actor.clone(), pt);
                        }
                        let mut h2_jobs = collect_ult_delay_jobs(
                            h1.sim,
                            &cur_decisions,
                            h1.next_dec_cursor,
                            h1_held,
                            h1_pending,
                            &action_overrides,
                            h1.player_turn_idx,
                            h1.turns_taken,
                            lns_budget,
                            cfg,
                            Some(&h1.actor),
                            12,
                            None,
                        )?;
                        for mut h2 in h2_jobs.drain(..) {
                            h2.job_id = paired_jobs.len();
                            paired_h1_meta.push((h1_dec.clone(), h1.replace_dec_idx));
                            paired_jobs.push(h2);
                        }
                    }

                    if !paired_jobs.is_empty() {
                        let paired_results = evaluate_ult_delay_jobs(
                            paired_jobs,
                            &cur_decisions,
                            &action_overrides,
                            policies,
                            cfg,
                            &best_metrics,
                            deadline,
                        )?;
                        total_evals += paired_results.len();
                        if let Some(best_pair) = paired_results.into_iter().next() {
                            if compare_rollouts_desc(&best_pair.metrics, &best_metrics)
                                == Ordering::Less
                            {
                                let (h1_dec, h1_replace_idx) =
                                    paired_h1_meta[best_pair.job_id].clone();
                                if let Some(idx) = h1_replace_idx {
                                    if idx < cur_decisions.len() {
                                        cur_decisions[idx] = h1_dec.clone();
                                    } else {
                                        cur_decisions.push(h1_dec.clone());
                                    }
                                } else {
                                    cur_decisions.push(h1_dec.clone());
                                }
                                if let Some(idx2) = best_pair.replace_dec_idx {
                                    if idx2 < cur_decisions.len() {
                                        cur_decisions[idx2] = best_pair.dec.clone();
                                    } else {
                                        cur_decisions.push(best_pair.dec.clone());
                                    }
                                } else {
                                    cur_decisions.push(best_pair.dec.clone());
                                }
                                added_holds.push(h1_dec);
                                added_holds.push(best_pair.dec);
                                best_metrics = best_pair.metrics;
                                best_summary = best_pair.summary;
                                best_sim = best_pair.sim;
                            }
                        }
                    }
                }
            }
            break;
        }
    }

    Ok(UltDelayRefineResult {
        best_metrics,
        best_summary,
        best_sim,
        added_holds,
        evaluations: total_evals,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// A single-ally `FriendSelect` target assignment discovered by `refine_ally_targets`.
#[derive(Debug, Clone)]
pub struct AllyTargetChange {
    pub actor: String,
    pub target: String,
    pub scope: String,
    pub av: f64,
    pub wave: i32,
}

pub struct AllyTargetRefineResult {
    pub best_metrics: RolloutMetrics,
    pub best_summary: BattleSummary,
    pub best_sim: TurnSimulator,
    pub changes: Vec<AllyTargetChange>,
    pub evaluations: usize,
    pub elapsed_ms: f64,
}

fn has_friend_select_skill(sim: &TurnSimulator, actor: &str) -> bool {
    sim.skill_sets.get(actor).is_some_and(|ss| {
        ss.skill_target_infos.values().any(|ti| {
            ti.get("TargetType").and_then(serde_json::Value::as_str) == Some("FriendSelect")
        })
    })
}

fn has_friend_select_ult(sim: &TurnSimulator, actor: &str) -> bool {
    let ult_sk_key = sim
        .world
        .control_skill_mapping
        .get(&(actor.to_string(), "ControlSkill03".to_string()))
        .map(String::as_str)
        .unwrap_or("Skill03");
    sim.skill_sets.get(actor).is_some_and(|ss| {
        !ss.ult_ability.is_empty()
            && ss
                .skill_target_infos
                .get(ult_sk_key)
                .and_then(|ti| ti.get("TargetType"))
                .and_then(serde_json::Value::as_str)
                == Some("FriendSelect")
    })
}

fn friend_select_allies_for_skill(sim: &TurnSimulator, actor: &str, sk_key: &str) -> Vec<String> {
    let exact = sim.valid_friend_select_targets(actor, sk_key);
    if !exact.is_empty() {
        return exact;
    }
    // Fallback: check any FriendSelect skill on this actor (e.g. mapped Skill12/Skill22).
    if let Some(ss) = sim.skill_sets.get(actor) {
        let mut keys: Vec<&String> = ss
            .skill_target_infos
            .iter()
            .filter(|(_, ti)| {
                ti.get("TargetType").and_then(serde_json::Value::as_str) == Some("FriendSelect")
            })
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        for k in keys {
            let v = sim.valid_friend_select_targets(actor, k);
            if !v.is_empty() {
                return v;
            }
        }
    }
    Vec::new()
}

fn friend_select_allies(sim: &TurnSimulator, actor: &str) -> Vec<String> {
    let direct = friend_select_allies_for_skill(sim, actor, "Skill02");
    if !direct.is_empty() {
        return direct;
    }
    sim.valid_servant_friend_select_targets(actor)
}

fn friend_select_ult_allies(sim: &TurnSimulator, actor: &str) -> Vec<String> {
    let ult_sk_key = sim
        .world
        .control_skill_mapping
        .get(&(actor.to_string(), "ControlSkill03".to_string()))
        .map(String::as_str)
        .unwrap_or("Skill03");
    friend_select_allies_for_skill(sim, actor, ult_sk_key)
}

/// Seed unset `default_ally_target` on controllable `FriendSelect` avatars using
/// `profile.ally_target_candidates(...).first()` so Phase 1 Policy Grid evaluates
/// teams with archetype-preferred support targets instead of slot order.
/// Existing explicit `default_ally_target` values are never overwritten.
pub(crate) fn seed_default_ally_targets(
    sim: &mut TurnSimulator,
    profile: &CompositeProfile,
) -> Vec<(String, Vec<String>, bool)> {
    if profile.profiles.is_empty() {
        return Vec::new();
    }
    let mut prep_sim = sim.clone();
    prep_sim.auto_ult = false;
    prep_sim.world.auto_ult = false;
    if !prep_sim.battle_started && prep_sim.start_battle(false).is_err() {
        return Vec::new();
    }
    let actor_names: Vec<String> = prep_sim
        .world
        .entities
        .iter()
        .filter(|e| is_controllable_player_avatar(&prep_sim, &e.name))
        .map(|e| e.name.clone())
        .collect();

    let mut seeded = Vec::new();
    for actor in actor_names {
        let already_set = sim
            .world
            .get_entity(&actor)
            .is_some_and(|e| e.default_ally_target.is_some());
        if already_set {
            continue;
        }
        let ult_sk_key = prep_sim
            .world
            .control_skill_mapping
            .get(&(actor.clone(), "ControlSkill03".to_string()))
            .map(String::as_str)
            .unwrap_or("Skill03");
        let has_non_ult_fs = prep_sim.skill_sets.get(&actor).is_some_and(|ss| {
            ss.skill_target_infos.iter().any(|(k, ti)| {
                k != ult_sk_key
                    && ti.get("TargetType").and_then(serde_json::Value::as_str)
                        == Some("FriendSelect")
            })
        });
        let has_ult_fs = has_friend_select_ult(&prep_sim, &actor);
        let (is_ult, raw_allies) = if has_non_ult_fs {
            let v = friend_select_allies(&prep_sim, &actor);
            if v.len() > 1 {
                (false, v)
            } else if has_ult_fs {
                (true, friend_select_ult_allies(&prep_sim, &actor))
            } else {
                continue;
            }
        } else if has_ult_fs {
            (true, friend_select_ult_allies(&prep_sim, &actor))
        } else if has_friend_select_skill(&prep_sim, &actor) {
            (false, friend_select_allies(&prep_sim, &actor))
        } else {
            let sv_tgts = prep_sim.valid_servant_friend_select_targets(&actor);
            if sv_tgts.is_empty() {
                continue;
            }
            (false, sv_tgts)
        };
        if raw_allies.len() <= 1 {
            continue;
        }
        let ranked = profile.ally_target_candidates(&prep_sim, &actor, is_ult, raw_allies);
        let non_self: Vec<String> = ranked.into_iter().filter(|a| a != &actor).collect();
        if let Some(best) = non_self.first() {
            if let Some(e) = sim.world.get_entity_mut(&actor) {
                e.default_ally_target = Some(best.clone());
                seeded.push((actor, non_self, is_ult));
            }
        }
    }
    seeded
}

pub struct JointTargetSweepResult {
    pub best_targets: FxHashMap<String, String>,
    pub best_metrics: RolloutMetrics,
    pub evaluations: usize,
    pub elapsed_ms: f64,
}

/// Fast Phase 1.5: parallel Cartesian sweep of `default_ally_target` across all `FriendSelect`
/// supports (e.g. 3x3 = 9 combos, capped at 27) BEFORE Beam Search so ult timing optimization
/// runs on the strongest support-target pairing instead of stale default targets.
pub fn sweep_joint_ally_targets(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    baseline: &RolloutMetrics,
    cfg: &BeamConfig,
) -> Result<JointTargetSweepResult, String> {
    let t0 = Instant::now();
    let mut prep_sim = base_sim.clone();
    prep_sim.auto_ult = false;
    prep_sim.world.auto_ult = false;
    for (name, pol) in policies {
        if let Some(e) = prep_sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    if !prep_sim.battle_started {
        prep_sim.start_battle(false)?;
    }

    let support_actors: Vec<String> = prep_sim
        .world
        .entities
        .iter()
        .filter(|e| {
            is_controllable_player_avatar(&prep_sim, &e.name)
                && has_friend_select_skill(&prep_sim, &e.name)
        })
        .map(|e| e.name.clone())
        .collect();

    if support_actors.is_empty() {
        return Ok(JointTargetSweepResult {
            best_targets: FxHashMap::default(),
            best_metrics: baseline.clone(),
            evaluations: 0,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let profile = cfg.profile.as_ref();
    let has_infinite_enemy = sim_has_infinite_enemy(&prep_sim);
    let mut combos: Vec<Vec<(String, String)>> = vec![Vec::new()];
    for sup in &support_actors {
        let raw_allies = friend_select_allies(&prep_sim, sup);
        let allies = profile.ally_target_candidates(&prep_sim, sup, false, raw_allies);
        if allies.len() <= 1 {
            continue;
        }
        let mut next = Vec::with_capacity((combos.len() * allies.len()).min(27));
        'outer: for base in &combos {
            for ally in &allies {
                let mut item = base.clone();
                item.push((sup.clone(), ally.clone()));
                next.push(item);
                if next.len() >= 27 {
                    break 'outer;
                }
            }
        }
        combos = next;
    }

    if combos.is_empty() || combos[0].is_empty() {
        return Ok(JointTargetSweepResult {
            best_targets: FxHashMap::default(),
            best_metrics: baseline.clone(),
            evaluations: 0,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let total_evals = combos.len();
    let init_cut = upper_bound_av_cutoff(baseline, cfg.av_budget, has_infinite_enemy);
    let cutoff_bits = AtomicU64::new(init_cut.to_bits());
    let work_queue: Mutex<Vec<Vec<(String, String)>>> = Mutex::new(combos);
    let scored: Mutex<Vec<(Vec<(String, String)>, RolloutMetrics)>> = Mutex::new(Vec::new());
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let n_jobs = cfg.workers.max(1).min(total_evals);

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let work_queue = &work_queue;
            let scored = &scored;
            let first_err = &first_err;
            let cutoff_bits = &cutoff_bits;
            let worker_base = prep_sim.clone();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let Some(assign) = ({ work_queue.lock().unwrap().pop() }) else {
                        break;
                    };
                    let t_s = Instant::now();
                    let mut csim = worker_base.clone();
                    for (sup, ally) in &assign {
                        if let Some(e) = csim.world.get_entity_mut(sup) {
                            e.default_ally_target = Some(ally.clone());
                        }
                    }
                    csim.auto_ult = true;
                    csim.world.auto_ult = true;
                    let dyn_budget = if has_infinite_enemy {
                        cfg.av_budget
                    } else {
                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                            .min(cfg.av_budget)
                    };
                    match csim.run_until_av(dyn_budget, cfg.max_turns) {
                        Ok(summary) => {
                            let m = collect_metrics(
                                &csim,
                                &summary,
                                policies.to_vec(),
                                t_s.elapsed().as_secs_f64() * 1000.0,
                            );
                            if m.victory && !has_infinite_enemy {
                                let cand_cut = (m.final_av + 0.05).min(cfg.av_budget);
                                let mut cur = cutoff_bits.load(AtomicOrdering::Relaxed);
                                while cand_cut < f64::from_bits(cur) {
                                    match cutoff_bits.compare_exchange_weak(
                                        cur,
                                        cand_cut.to_bits(),
                                        AtomicOrdering::Relaxed,
                                        AtomicOrdering::Relaxed,
                                    ) {
                                        Ok(_) => break,
                                        Err(prev) => cur = prev,
                                    }
                                }
                            }
                            scored.lock().unwrap().push((assign, m));
                        }
                        Err(e) => {
                            let mut err = first_err.lock().unwrap();
                            if err.is_none() {
                                *err = Some(e);
                            }
                        }
                    }
                })
                .expect("spawn joint target sweep worker");
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }

    let mut best_metrics = baseline.clone();
    let mut best_targets: FxHashMap<String, String> = FxHashMap::default();
    for (assign, m) in scored.into_inner().unwrap() {
        if compare_rollouts_desc(&m, &best_metrics) == std::cmp::Ordering::Less {
            best_metrics = m;
            best_targets = assign.into_iter().collect();
        }
    }

    Ok(JointTargetSweepResult {
        best_targets,
        best_metrics,
        evaluations: total_evals,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

pub struct EnemyTargetSweepResult {
    pub best_policy: Option<String>,
    /// Optional per-wave enemy target overrides (`wave -> policy`, e.g. `1 -> "lowest_hp"`).
    pub best_wave_policies: FxHashMap<i32, String>,
    /// Optional per-actor enemy target overrides (`actor_name -> policy`).
    pub best_actor_policies: FxHashMap<String, String>,
    pub best_metrics: RolloutMetrics,
    pub evaluations: usize,
    pub elapsed_ms: f64,
}

impl EnemyTargetSweepResult {
    pub fn has_changes(&self) -> bool {
        self.best_policy.is_some()
            || !self.best_wave_policies.is_empty()
            || !self.best_actor_policies.is_empty()
    }

    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(ref p) = self.best_policy {
            parts.push(p.clone());
        }
        if !self.best_wave_policies.is_empty() {
            let mut ws: Vec<(i32, &String)> = self
                .best_wave_policies
                .iter()
                .map(|(&w, p)| (w, p))
                .collect();
            ws.sort_by_key(|(w, _)| *w);
            for (w, p) in ws {
                parts.push(format!("W{w}:{p}"));
            }
        }
        if !self.best_actor_policies.is_empty() {
            let mut acts: Vec<(&String, &String)> = self.best_actor_policies.iter().collect();
            acts.sort_by_key(|(a, _)| *a);
            for (a, p) in acts {
                parts.push(format!("{a}:{p}"));
            }
        }
        if parts.is_empty() {
            "boss".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Apply global, per-wave, and per-actor enemy target policies discovered by
/// `sweep_enemy_target_policy` onto a `TurnSimulator`.
pub fn apply_enemy_target_sweep(sim: &mut TurnSimulator, es: &EnemyTargetSweepResult) {
    for e in &mut sim.world.entities {
        if e.is_enemy || e.is_countdown || e.is_battle_event {
            continue;
        }
        if let Some(ref mode) = es.best_policy {
            e.enemy_target_policy = Some(mode.clone());
        }
        for (&wave, mode) in &es.best_wave_policies {
            e.wave_enemy_target_policies.insert(wave, mode.clone());
        }
        if let Some(actor_mode) = es.best_actor_policies.get(&e.name) {
            e.wave_enemy_target_policies.clear();
            e.enemy_target_policy = Some(actor_mode.clone());
        }
    }
}

fn is_meaningful_target_gain(cand: &RolloutMetrics, base: &RolloutMetrics) -> bool {
    if compare_rollouts_desc(cand, base) != Ordering::Less {
        return false;
    }
    if cand.victory && !base.victory {
        return true;
    }
    if cand.victory && base.victory {
        if cand.final_av + AV_TIE_EPS < base.final_av {
            return true;
        }
        for (&cw, &bw) in cand.wave_clear_avs.iter().zip(base.wave_clear_avs.iter()) {
            if cw + 0.05 < bw {
                return true;
            }
        }
        return cand.player_damage > base.player_damage * 1.01;
    }
    if !cand.defeat && !base.victory {
        return cand.final_wave > base.final_wave
            || cand.remaining_enemy_hp_ratio + 0.005 < base.remaining_enemy_hp_ratio
            || cand.player_damage > base.player_damage * 1.01;
    }
    false
}

/// Parallel sweep of enemy target focus BEFORE Beam Search:
/// 1) Global team-wide modes (`unbroken`, `broken`, `lowest_hp`, `center`) vs `boss`;
/// 2) Per-wave overrides (`Wave 1` / `Wave 2`) when battle spans 2+ waves;
/// 3) Per-actor overrides (e.g. sub-DPS focusing `unbroken`/`lowest_hp` while main DPS focuses `boss`).
pub fn sweep_enemy_target_policy(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    baseline: &RolloutMetrics,
    cfg: &BeamConfig,
) -> Result<EnemyTargetSweepResult, String> {
    let t0 = Instant::now();
    let mut prep_sim = base_sim.clone();
    prep_sim.auto_ult = false;
    prep_sim.world.auto_ult = false;
    for (name, pol) in policies {
        if let Some(e) = prep_sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    if !prep_sim.battle_started {
        prep_sim.start_battle(false)?;
    }

    let mut total_evals = 0usize;
    let mut best_policy: Option<String> = None;
    let mut best_wave_policies: FxHashMap<i32, String> = FxHashMap::default();
    let mut best_actor_policies: FxHashMap<String, String> = FxHashMap::default();
    let mut best_metrics = baseline.clone();

    let has_infinite_enemy = sim_has_infinite_enemy(&prep_sim);
    // Helper to evaluate a batch of `(tag, mutator)` configs in parallel with Branch & Bound.
    let eval_batch = |batch_base: &TurnSimulator,
                      cur_best: &RolloutMetrics,
                      items: Vec<(String, Box<dyn Fn(&mut TurnSimulator) + Send + Sync>)>|
     -> Result<Vec<(String, RolloutMetrics)>, String> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let init_cut = upper_bound_av_cutoff(cur_best, cfg.av_budget, has_infinite_enemy);
        let cutoff_bits = AtomicU64::new(init_cut.to_bits());
        let n_jobs = cfg.workers.max(1).min(items.len());
        let work_queue = Mutex::new(items);
        let scored: Mutex<Vec<(String, RolloutMetrics)>> = Mutex::new(Vec::new());
        let first_err: Mutex<Option<String>> = Mutex::new(None);

        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let work_queue = &work_queue;
                let scored = &scored;
                let first_err = &first_err;
                let cutoff_bits = &cutoff_bits;
                let worker_base = batch_base.clone();
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let Some((tag, apply_fn)) = ({ work_queue.lock().unwrap().pop() }) else {
                            break;
                        };
                        let t_s = Instant::now();
                        let mut csim = worker_base.clone();
                        apply_fn(&mut csim);
                        csim.auto_ult = true;
                        csim.world.auto_ult = true;
                        let dyn_budget = if has_infinite_enemy {
                            cfg.av_budget
                        } else {
                            f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                .min(cfg.av_budget)
                        };
                        match csim.run_until_av(dyn_budget, cfg.max_turns) {
                            Ok(summary) => {
                                let m = collect_metrics(
                                    &csim,
                                    &summary,
                                    policies.to_vec(),
                                    t_s.elapsed().as_secs_f64() * 1000.0,
                                );
                                if m.victory && !has_infinite_enemy {
                                    let cand_cut = (m.final_av + 0.05).min(cfg.av_budget);
                                    let mut cur = cutoff_bits.load(AtomicOrdering::Relaxed);
                                    while cand_cut < f64::from_bits(cur) {
                                        match cutoff_bits.compare_exchange_weak(
                                            cur,
                                            cand_cut.to_bits(),
                                            AtomicOrdering::Relaxed,
                                            AtomicOrdering::Relaxed,
                                        ) {
                                            Ok(_) => break,
                                            Err(prev) => cur = prev,
                                        }
                                    }
                                }
                                scored.lock().unwrap().push((tag, m));
                            }
                            Err(e) => {
                                let mut eg = first_err.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(e);
                                }
                                break;
                            }
                        }
                    })
                    .expect("spawn enemy target sweep worker");
            }
        });

        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }
        let mut results = scored.into_inner().unwrap();
        results.sort_by(|a, b| compare_rollouts_desc(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
        Ok(results)
    };

    // Stage 1: Global team-wide enemy target policy (5 evals).
    let global_modes: [&'static str; 5] = ["unbroken", "broken", "lowest_hp", "center", "adds"];
    let stage1_items: Vec<(String, Box<dyn Fn(&mut TurnSimulator) + Send + Sync>)> = global_modes
        .iter()
        .map(|&mode| {
            let f: Box<dyn Fn(&mut TurnSimulator) + Send + Sync> = Box::new(move |csim| {
                for e in &mut csim.world.entities {
                    if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                        e.enemy_target_policy = Some(mode.to_string());
                    }
                }
            });
            (mode.to_string(), f)
        })
        .collect();
    total_evals += stage1_items.len();
    let stage1_res = eval_batch(&prep_sim, &best_metrics, stage1_items)?;
    if let Some((mode, m)) = stage1_res.into_iter().next() {
        if is_meaningful_target_gain(&m, &best_metrics) {
            best_policy = Some(mode.clone());
            best_metrics = m;
            for e in &mut prep_sim.world.entities {
                if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                    e.enemy_target_policy = Some(mode.clone());
                }
            }
        }
    }

    // Stage 2: Per-wave enemy target override (Wave 1 vs Wave 2+) when multi-wave.
    let base_mode_str = best_policy.as_deref().unwrap_or("boss").to_string();
    if best_metrics.final_wave >= 2 || baseline.final_wave >= 2 {
        let wave_modes: [&'static str; 5] = ["boss", "unbroken", "lowest_hp", "center", "adds"];
        for target_wave in [1i32, 2i32] {
            let mut stage2_items: Vec<(String, Box<dyn Fn(&mut TurnSimulator) + Send + Sync>)> =
                Vec::new();
            for &mode in &wave_modes {
                if mode == base_mode_str {
                    continue;
                }
                let f: Box<dyn Fn(&mut TurnSimulator) + Send + Sync> = Box::new(move |csim| {
                    for e in &mut csim.world.entities {
                        if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                            e.wave_enemy_target_policies
                                .insert(target_wave, mode.to_string());
                        }
                    }
                });
                stage2_items.push((mode.to_string(), f));
            }
            total_evals += stage2_items.len();
            let stage2_res = eval_batch(&prep_sim, &best_metrics, stage2_items)?;
            if let Some((mode, m)) = stage2_res.into_iter().next() {
                if is_meaningful_target_gain(&m, &best_metrics) {
                    best_wave_policies.insert(target_wave, mode.clone());
                    best_metrics = m;
                    for e in &mut prep_sim.world.entities {
                        if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                            e.wave_enemy_target_policies
                                .insert(target_wave, mode.clone());
                        }
                    }
                }
            }
        }
    }

    // Stage 3: Per-actor enemy target override (single best actor override on top of Stage 1/2).
    let team_actors: Vec<String> = prep_sim
        .world
        .entities
        .iter()
        .filter(|e| is_controllable_player_avatar(&prep_sim, &e.name))
        .map(|e| e.name.clone())
        .collect();
    if !team_actors.is_empty() {
        let actor_modes: [&'static str; 4] = ["boss", "unbroken", "lowest_hp", "center"];
        let mut stage3_items: Vec<(String, Box<dyn Fn(&mut TurnSimulator) + Send + Sync>)> =
            Vec::new();
        for actor in &team_actors {
            for &mode in &actor_modes {
                if best_wave_policies.is_empty() && mode == base_mode_str {
                    continue;
                }
                let a_clone = actor.clone();
                let tag = format!("{actor}\x1f{mode}");
                let f: Box<dyn Fn(&mut TurnSimulator) + Send + Sync> = Box::new(move |csim| {
                    if let Some(e) = csim.world.get_entity_mut(&a_clone) {
                        e.wave_enemy_target_policies.clear();
                        e.enemy_target_policy = Some(mode.to_string());
                    }
                });
                stage3_items.push((tag, f));
            }
        }
        total_evals += stage3_items.len();
        let stage3_res = eval_batch(&prep_sim, &best_metrics, stage3_items)?;
        if let Some((tag, m)) = stage3_res.into_iter().next() {
            if is_meaningful_target_gain(&m, &best_metrics) {
                if let Some((actor, mode)) = tag.split_once('\x1f') {
                    best_actor_policies.insert(actor.to_string(), mode.to_string());
                    best_metrics = m;
                }
            }
        }
    }

    Ok(EnemyTargetSweepResult {
        best_policy,
        best_wave_policies,
        best_actor_policies,
        best_metrics,
        evaluations: total_evals,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Parallel refinement of `FriendSelect` single-ally targeting:
/// 1) Global `default_ally_target` sweep for every support avatar with a `FriendSelect` skill/ult;
/// 2) Per-ult target override sweep (cloning right before each `FriendSelect` ultimate cast,
///    e.g., directing a support's 2nd ult to a different carry/sub-DPS).
pub fn refine_ally_targets(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    ult_decisions: &[UltDecision],
    initial_best: (RolloutMetrics, BattleSummary, TurnSimulator),
    cfg: &BeamConfig,
) -> Result<AllyTargetRefineResult, String> {
    let t0 = Instant::now();
    let (mut best_metrics, mut best_summary, mut best_sim) = initial_best;
    let mut changes: Vec<AllyTargetChange> = Vec::new();
    let mut total_evals = 0usize;

    let mut prep_sim = base_sim.clone();
    prep_sim.auto_ult = false;
    prep_sim.world.auto_ult = false;
    for (name, pol) in policies {
        if let Some(e) = prep_sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    if !prep_sim.battle_started {
        prep_sim.start_battle(false)?;
    }

    let support_actors: Vec<String> = prep_sim
        .world
        .entities
        .iter()
        .filter(|e| {
            is_controllable_player_avatar(&prep_sim, &e.name)
                && has_friend_select_skill(&prep_sim, &e.name)
        })
        .map(|e| e.name.clone())
        .collect();

    if support_actors.is_empty() {
        return Ok(AllyTargetRefineResult {
            best_metrics,
            best_summary,
            best_sim,
            changes,
            evaluations: 0,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let profile = cfg.profile.as_ref();
    let has_infinite_enemy = sim_has_infinite_enemy(&prep_sim);

    // Stage A: Global default_ally_target sweep for each FriendSelect support.
    let mut best_defaults: FxHashMap<String, String> = FxHashMap::default();
    for sup in &support_actors {
        let raw_allies = friend_select_allies(&prep_sim, sup);
        let allies = profile.ally_target_candidates(&prep_sim, sup, false, raw_allies);
        if allies.len() <= 1 {
            continue;
        }
        let init_cut = upper_bound_av_cutoff(&best_metrics, cfg.av_budget, has_infinite_enemy);
        let cutoff_bits = AtomicU64::new(init_cut.to_bits());
        let work_queue: Mutex<Vec<String>> = Mutex::new(allies);
        let scored: Mutex<Vec<(String, RolloutMetrics, BattleSummary, TurnSimulator)>> =
            Mutex::new(Vec::new());
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let n_jobs = cfg.workers.max(1).min(4);
        let empty_overrides: FxHashMap<usize, ActionKind> = FxHashMap::default();

        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let work_queue = &work_queue;
                let scored = &scored;
                let first_err = &first_err;
                let cutoff_bits = &cutoff_bits;
                let worker_base = prep_sim.clone();
                let defaults_ref = &best_defaults;
                let empty_overrides = &empty_overrides;
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let Some(ally) = ({ work_queue.lock().unwrap().pop() }) else {
                            break;
                        };
                        let t_s = Instant::now();
                        let mut csim = worker_base.clone();
                        for (k, v) in defaults_ref {
                            if let Some(e) = csim.world.get_entity_mut(k) {
                                e.default_ally_target = Some(v.clone());
                            }
                        }
                        if let Some(e) = csim.world.get_entity_mut(sup) {
                            e.default_ally_target = Some(ally.clone());
                        }
                        let dyn_budget = if has_infinite_enemy {
                            cfg.av_budget
                        } else {
                            f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                .min(cfg.av_budget)
                        };
                        match replay_ult_decisions_and_finish(
                            &mut csim,
                            ult_decisions,
                            0,
                            FxHashMap::default(),
                            FxHashMap::default(),
                            empty_overrides,
                            0,
                            0,
                            dyn_budget,
                            cfg.max_turns,
                            profile,
                        ) {
                            Ok(sum) => {
                                if sum.victory && !has_infinite_enemy {
                                    let nc = (sum.final_av + 0.05).min(cfg.av_budget);
                                    let prev =
                                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed));
                                    if nc < prev {
                                        cutoff_bits.store(nc.to_bits(), AtomicOrdering::Relaxed);
                                    }
                                }
                                let ems = t_s.elapsed().as_secs_f64() * 1000.0;
                                let m = collect_metrics(&csim, &sum, policies.to_vec(), ems);
                                scored.lock().unwrap().push((ally, m, sum, csim));
                            }
                            Err(e) => {
                                let mut eg = first_err.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(e);
                                }
                                break;
                            }
                        }
                    })
                    .expect("spawn ally target worker");
            }
        });

        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }
        let mut results = scored.into_inner().unwrap();
        total_evals += results.len();
        results.sort_by(|a, b| compare_rollouts_desc(&a.1, &b.1));
        if let Some((ally, m, sum, csim)) = results.into_iter().next() {
            if compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
                best_defaults.insert(sup.clone(), ally.clone());
                changes.push(AllyTargetChange {
                    actor: sup.clone(),
                    target: ally,
                    scope: "全局单体目标".to_string(),
                    av: 0.0,
                    wave: 1,
                });
                best_metrics = m;
                best_summary = sum;
                best_sim = csim;
            }
        }
    }

    // Stage B: Multi-round per-ult FriendSelect target coordinate descent.
    // Commits the best improving `(actor, ult_nth) -> target` override each round so mixed
    // sequences (e.g. ally A, ally A, ally B, ally B) can be discovered without hardcoding.
    let ult_supports: FxHashSet<String> = support_actors
        .iter()
        .filter(|a| has_friend_select_ult(&prep_sim, a))
        .cloned()
        .collect();
    if !ult_supports.is_empty() {
        let mut committed_overrides: FxHashMap<(String, usize), String> = FxHashMap::default();
        const MAX_STAGE_B_ROUNDS: usize = 4;
        for _round in 0..MAX_STAGE_B_ROUNDS {
            let mut sim = prep_sim.clone();
            for (k, v) in &best_defaults {
                if let Some(e) = sim.world.get_entity_mut(k) {
                    e.default_ally_target = Some(v.clone());
                }
            }
            let replay_budget = if best_metrics.victory && !has_infinite_enemy {
                (best_metrics.final_av + 1.0).min(cfg.av_budget)
            } else {
                cfg.av_budget
            };
            let mut dec_cursor = 0usize;
            let mut held_rules: FxHashMap<String, HoldRule> = FxHashMap::default();
            let mut pending_targets: FxHashMap<String, String> = FxHashMap::default();
            let mut turns_taken = 0usize;
            let mut ult_counts: FxHashMap<String, usize> = FxHashMap::default();
            // (actor, ult_nth, av, wave, target_ally, turns_taken, ult_counts_after, cloned_sim)
            let mut candidates: Vec<(
                String,
                usize,
                f64,
                i32,
                String,
                usize,
                FxHashMap<String, usize>,
                TurnSimulator,
            )> = Vec::new();

            sim.auto_ult = false;
            sim.world.auto_ult = false;
            while turns_taken < cfg.max_turns && candidates.len() < 36 {
                if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
                    break;
                }
                release_holds_before_step(&mut sim, &mut held_rules);
                let mut ult_guard = 0usize;
                while ult_guard < 32 {
                    ult_guard += 1;
                    let Some(ready_actor) = first_ready_unheld_ult(&sim, &held_rules, profile) else {
                        break;
                    };
                    let mut should_cast = true;
                    let mut explicit_tgt: Option<String> = None;
                    let mut hold_dec: Option<UltDecision> = None;
                    if dec_cursor < ult_decisions.len()
                        && ult_decisions[dec_cursor].actor == ready_actor
                    {
                        should_cast = ult_decisions[dec_cursor].choice == UltChoice::Cast;
                        explicit_tgt = ult_decisions[dec_cursor].target.clone();
                        hold_dec = Some(ult_decisions[dec_cursor].clone());
                        dec_cursor += 1;
                    }
                    if should_cast {
                        let mut ov_tgt: Option<String> = None;
                        if ult_supports.contains(&ready_actor) {
                            let nth = {
                                let c = ult_counts.entry(ready_actor.clone()).or_insert(0);
                                *c += 1;
                                *c
                            };
                            ov_tgt = committed_overrides.get(&(ready_actor.clone(), nth)).cloned();
                            let raw_allies = friend_select_ult_allies(&sim, &ready_actor);
                            let allies =
                                profile.ally_target_candidates(&sim, &ready_actor, true, raw_allies);
                            let cur_def = ov_tgt
                                .as_deref()
                                .or(explicit_tgt.as_deref())
                                .or_else(|| pending_targets.get(&ready_actor).map(String::as_str))
                                .unwrap_or_else(|| {
                                    sim.world
                                        .get_entity(&ready_actor)
                                        .and_then(|e| e.default_ally_target.as_deref())
                                        .unwrap_or("")
                                });
                            for ally in allies {
                                if ally != cur_def && candidates.len() < 36 {
                                    candidates.push((
                                        ready_actor.clone(),
                                        nth,
                                        sim.world.current_av,
                                        sim.world.current_wave,
                                        ally,
                                        turns_taken,
                                        ult_counts.clone(),
                                        sim.clone(),
                                    ));
                                }
                            }
                        }
                        let pending_tgt = pending_targets.remove(&ready_actor);
                        let tgt_arg = ov_tgt.or(explicit_tgt).or(pending_tgt).map(|t| vec![t]);
                        if sim.cast_ultimate(&ready_actor, tgt_arg)? {
                            clear_next_turn_holds(&mut held_rules);
                        } else {
                            held_rules.insert(ready_actor, HoldRule::NextTurn);
                        }
                    } else {
                        if let Some(ref pt) = hold_dec.as_ref().and_then(|d| d.target.as_ref()) {
                            pending_targets.insert(ready_actor.clone(), (*pt).clone());
                        }
                        insert_hold_from_decision(&mut held_rules, ready_actor, hold_dec.as_ref());
                    }
                }
                if !has_living_side(&sim, true)
                    || !has_living_side(&sim, false)
                    || sim.peek_landing_av() > replay_budget + 1e-6
                {
                    break;
                }
                let prev_av = sim.world.current_av;
                let prev_wave = sim.world.current_wave;
                let prev_actor = sim.peek_next_actor();
                let was_player = prev_actor
                    .as_deref()
                    .is_some_and(|a| is_controllable_player_avatar(&sim, a));
                if sim.step(None, None)?.is_none() {
                    break;
                }
                turns_taken += 1;
                tick_holds_after_step(
                    &mut sim,
                    &mut held_rules,
                    prev_actor.as_deref(),
                    was_player,
                    prev_av,
                    prev_wave,
                );
            }

            if candidates.is_empty() {
                break;
            }
            let init_cut = if best_metrics.victory {
                (best_metrics.final_av + 0.05).min(cfg.av_budget)
            } else {
                cfg.av_budget
            };
            let cutoff_bits = AtomicU64::new(init_cut.to_bits());
            let n_jobs = cfg.workers.max(1).min(candidates.len());
            let work_queue = Mutex::new(candidates);
            let scored: Mutex<
                Vec<(
                    String,
                    usize,
                    f64,
                    i32,
                    String,
                    RolloutMetrics,
                    BattleSummary,
                    TurnSimulator,
                )>,
            > = Mutex::new(Vec::new());
            let first_err: Mutex<Option<String>> = Mutex::new(None);
            let base_overrides = &committed_overrides;
            let ult_supports_ref = &ult_supports;

            std::thread::scope(|s| {
                for _ in 0..n_jobs {
                    let work_queue = &work_queue;
                    let scored = &scored;
                    let first_err = &first_err;
                    let cutoff_bits = &cutoff_bits;
                    std::thread::Builder::new()
                        .stack_size(16 * 1024 * 1024)
                        .spawn_scoped(s, move || loop {
                            if first_err.lock().unwrap().is_some() {
                                break;
                            }
                            let Some((actor, nth, av, wave, ally, t_done, mut local_counts, mut csim)) =
                                ({ work_queue.lock().unwrap().pop() })
                            else {
                                break;
                            };
                            let t_s = Instant::now();
                            if let Err(e) = csim.cast_ultimate(&actor, Some(vec![ally.clone()])) {
                                let mut eg = first_err.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(e);
                                }
                                break;
                            }
                            let dyn_budget = if has_infinite_enemy {
                                cfg.av_budget
                            } else {
                                f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                    .min(cfg.av_budget)
                            };
                            let mut err_opt: Option<String> = None;
                            let mut cur_turns = t_done;
                            let has_future_ov = base_overrides.iter().any(|((k, u), _)| {
                                *u > local_counts.get(k).copied().unwrap_or(0)
                            });
                            if has_future_ov {
                                let mut local_holds: FxHashMap<String, HoldRule> =
                                    FxHashMap::default();
                                csim.auto_ult = false;
                                csim.world.auto_ult = false;
                                while cur_turns < cfg.max_turns {
                                    if !has_living_side(&csim, true)
                                        || !has_living_side(&csim, false)
                                    {
                                        break;
                                    }
                                    release_holds_before_step(&mut csim, &mut local_holds);
                                    let mut ug = 0usize;
                                    while ug < 32 {
                                        ug += 1;
                                        let Some(ra) =
                                            first_ready_unheld_ult(&csim, &local_holds, profile)
                                        else {
                                            break;
                                        };
                                        let tgt_arg = if ult_supports_ref.contains(&ra) {
                                            let c = local_counts.entry(ra.clone()).or_insert(0);
                                            *c += 1;
                                            base_overrides
                                                .get(&(ra.clone(), *c))
                                                .cloned()
                                                .map(|t| vec![t])
                                        } else {
                                            None
                                        };
                                        match csim.cast_ultimate(&ra, tgt_arg) {
                                            Ok(true) => clear_next_turn_holds(&mut local_holds),
                                            Ok(false) => {
                                                local_holds.insert(ra, HoldRule::NextTurn);
                                            }
                                            Err(e) => {
                                                err_opt = Some(e);
                                                break;
                                            }
                                        }
                                    }
                                    if err_opt.is_some()
                                        || !has_living_side(&csim, true)
                                        || !has_living_side(&csim, false)
                                        || csim.peek_landing_av() > dyn_budget + 1e-6
                                    {
                                        break;
                                    }
                                    let prev_av = csim.world.current_av;
                                    let prev_wave = csim.world.current_wave;
                                    let prev_actor = csim.peek_next_actor();
                                    let was_player = prev_actor
                                        .as_deref()
                                        .is_some_and(|a| is_controllable_player_avatar(&csim, a));
                                    match csim.step(None, None) {
                                        Ok(Some(_)) => {
                                            cur_turns += 1;
                                            tick_holds_after_step(
                                                &mut csim,
                                                &mut local_holds,
                                                prev_actor.as_deref(),
                                                was_player,
                                                prev_av,
                                                prev_wave,
                                            );
                                        }
                                        Ok(None) => break,
                                        Err(e) => {
                                            err_opt = Some(e);
                                            break;
                                        }
                                    }
                                    if !base_overrides.iter().any(|((k, u), _)| {
                                        *u > local_counts.get(k).copied().unwrap_or(0)
                                    }) {
                                        break;
                                    }
                                }
                            }
                            if let Some(e) = err_opt {
                                let mut eg = first_err.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(e);
                                }
                                break;
                            }
                            csim.auto_ult = true;
                            csim.world.auto_ult = true;
                            let rem = cfg.max_turns.saturating_sub(cur_turns).max(1);
                            match csim.run_until_av(dyn_budget, rem) {
                                Ok(sum) => {
                                    if sum.victory && !has_infinite_enemy {
                                        let nc = (sum.final_av + 0.05).min(cfg.av_budget);
                                        let prev = f64::from_bits(
                                            cutoff_bits.load(AtomicOrdering::Relaxed),
                                        );
                                        if nc < prev {
                                            cutoff_bits
                                                .store(nc.to_bits(), AtomicOrdering::Relaxed);
                                        }
                                    }
                                    let ems = t_s.elapsed().as_secs_f64() * 1000.0;
                                    let m = collect_metrics(&csim, &sum, policies.to_vec(), ems);
                                    scored
                                        .lock()
                                        .unwrap()
                                        .push((actor, nth, av, wave, ally, m, sum, csim));
                                }
                                Err(e) => {
                                    let mut eg = first_err.lock().unwrap();
                                    if eg.is_none() {
                                        *eg = Some(e);
                                    }
                                    break;
                                }
                            }
                        })
                        .expect("spawn ult target worker");
                }
            });

            if let Some(e) = first_err.into_inner().unwrap() {
                return Err(e);
            }
            let mut results = scored.into_inner().unwrap();
            total_evals += results.len();
            results.sort_by(|a, b| compare_rollouts_desc(&a.5, &b.5));
            let mut improved = false;
            if let Some((actor, nth, av, wave, ally, m, sum, csim)) = results.into_iter().next() {
                if compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
                    committed_overrides.insert((actor.clone(), nth), ally.clone());
                    changes.retain(|c| !(c.actor == actor && c.scope == format!("第{nth}次终结技目标")));
                    changes.push(AllyTargetChange {
                        actor,
                        target: ally,
                        scope: format!("第{nth}次终结技目标"),
                        av,
                        wave,
                    });
                    best_metrics = m;
                    best_summary = sum;
                    best_sim = csim;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }

    Ok(AllyTargetRefineResult {
        best_metrics,
        best_summary,
        best_sim,
        changes,
        evaluations: total_evals,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsr_data::{AbilityIndex, GameDataLoader};
    use hsr_kernel::builder::build_battle;
    use hsr_kernel::damage::CritMode;
    use hsr_reconcile::{build_freerun_spec_from_v2_log, find_golden_case, resolve_case_path};
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn test_beam_search_never_worse_than_baseline_and_deadlock_free() {
        let handle = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .to_path_buf();
                let data_root = repo_root.join("data").join("TurnBasedGameData");
                let Some(gc) = find_golden_case("貊泽遐蝶风堇星期日异相仲裁") else {
                    return;
                };
                let log_path = resolve_case_path(&repo_root, gc);
                let idx = Arc::new(AbilityIndex::load_from_root(&data_root).expect("load index"));
                let mut loader = GameDataLoader::with_ability_index(&data_root, idx);
                let (mut spec, _log_av) =
                    build_freerun_spec_from_v2_log(&mut loader, &log_path)
                        .expect("build freerun spec");
                spec.crit_mode = Some(CritMode::Expected);
                spec.auto_ult = true;
                let policies: Vec<(String, String)> = spec
                    .team
                    .iter()
                    .map(|m| (m.name.clone(), m.policy.clone()))
                    .collect();
                let mut base_sim = build_battle(&mut loader, &spec).expect("build battle");
                base_sim.start_battle(false).expect("start battle");

                let cfg = BeamConfig {
                    beam_width: 3,
                    max_windows: 6,
                    av_budget: 120.0,
                    max_turns: 120,
                    workers: 2,
                    priors: SolverPriors::default(),
                    profile: Arc::new(crate::solver::detect_profiles(&base_sim)),
                };
                let res =
                    beam_search_ult_timing(&base_sim, policies, &cfg).expect("beam search");
                assert!(res.evaluations >= 1);
                assert_ne!(
                    compare_rollouts_desc(&res.best_metrics, &res.baseline_metrics),
                    Ordering::Greater,
                    "beam search must never degrade baseline"
                );
            })
            .expect("spawn test thread");
        handle.join().expect("join test thread");
    }

    #[test]
    fn test_solver_priors_detects_aa_equipment() {
        use hsr_kernel::builder::{BattleSetupSpec, TeamMemberSetup};
        let mk = |name: &str, avatar_id: i64, eidolon: i64, lc: Option<i64>, relics: Vec<(i64, i64)>| {
            TeamMemberSetup {
                avatar_id,
                eidolon,
                name: name.to_string(),
                light_cone_id: lc,
                relic_sets: relics,
                ..Default::default()
            }
        };
        let spec = BattleSetupSpec {
            stage_id: 1,
            team: vec![
                mk("Eagle4", 1001, 0, None, vec![(110, 4)]),
                mk("Eagle2Only", 1001, 0, None, vec![(110, 2)]),
                mk("DddHolder", 1001, 0, Some(21018), vec![]),
                mk("Messenger4", 1001, 0, None, vec![(114, 4)]),
                mk("FugueE2", 1225, 2, None, vec![]),
                mk("FugueE0", 1225, 0, None, vec![]),
                mk("Robin", 1309, 0, None, vec![]),
            ],
            ..Default::default()
        };
        let priors = SolverPriors::from_setup(&spec);
        assert!(priors.self_aa_on_ult_actors.contains("Eagle4"));
        assert!(!priors.self_aa_on_ult_actors.contains("Eagle2Only"));
        assert!(priors.team_aa_on_ult_actors.contains("DddHolder"));
        assert!(priors.team_aa_on_ult_actors.contains("Messenger4"));
        assert!(priors.team_aa_on_ult_actors.contains("FugueE2"));
        assert!(!priors.team_aa_on_ult_actors.contains("FugueE0"));
        assert!(priors.team_aa_on_ult_actors.contains("Robin"));
        assert!(!priors.is_empty());
    }

    #[test]
    fn test_hold_rule_variants_non_trivial_and_formatting() {
        assert!(!HoldRule::NextTurn.is_non_trivial());
        assert!(HoldRule::NextTurn.format_short().is_none());
        assert!(HoldRule::NextTurn.format_human().is_none());

        let rules = vec![
            HoldRule::UntilBeforeActorTurn {
                target_actor: "Carry".to_string(),
                remaining_player_turns: 4,
            },
            HoldRule::UntilAfterActorTurn {
                target_actor: "Carry".to_string(),
                remaining_target_turns: 2,
                remaining_player_turns: 6,
            },
            HoldRule::UntilNextWave { start_wave: 1 },
            HoldRule::UntilStateEnd {
                target_actor: "Carry".to_string(),
                modifier_uid: 42,
                remaining_player_turns: 16,
            },
            HoldRule::UntilBeforeEnemyTurn {
                remaining_player_turns: 4,
            },
            HoldRule::UntilAfterEnemyBreak {
                target_enemy: None,
                remaining_player_turns: 4,
            },
            HoldRule::UntilAfterElationTime {
                saw_elation_time: false,
                remaining_player_turns: 6,
            },
            HoldRule::UntilAfterMemospriteTurn {
                target_memosprite: Some("Memo".to_string()),
                remaining_player_turns: 4,
            },
        ];
        for r in &rules {
            assert!(r.is_non_trivial(), "expected non-trivial for {r:?}");
            assert!(r.format_short().is_some(), "missing short format for {r:?}");
            assert!(r.format_human().is_some(), "missing human format for {r:?}");
        }
    }

    #[test]
    fn test_upper_bound_av_cutoff_guards_infinite_enemy() {
        let mut win = RolloutMetrics {
            policies: vec![],
            victory: true,
            defeat: false,
            final_av: 120.0,
            final_cycle: 0,
            final_wave: 2,
            wave_clear_avs: vec![50.0],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 10,
            total_actions: 20,
            ult_count: 4,
            player_damage: 1_000_000.0,
            player_hits: 50,
            total_damage: 1_000_000.0,
            dpav100: 833_333.0,
            by_actor_damage: Default::default(),
            elapsed_ms: 1.0,
        };
        assert!((upper_bound_av_cutoff(&win, 300.0, false) - 120.05).abs() < 1e-9);
        assert!((upper_bound_av_cutoff(&win, 300.0, true) - 300.0).abs() < 1e-9);
        win.victory = false;
        assert!((upper_bound_av_cutoff(&win, 300.0, false) - 300.0).abs() < 1e-9);
    }

    #[test]
    fn test_is_distinct_beam_path_filters_twins_and_prefixes() {
        let mk_m = |av: f64, dmg: f64| RolloutMetrics {
            policies: vec![],
            victory: true,
            defeat: false,
            final_av: av,
            final_cycle: 1,
            final_wave: 1,
            wave_clear_avs: vec![],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 10,
            total_actions: 12,
            ult_count: 3,
            player_damage: dmg,
            player_hits: 20,
            total_damage: dmg,
            dpav100: dmg,
            by_actor_damage: Default::default(),
            elapsed_ms: 1.0,
        };
        let mk_h = |actor: &str, av: f64| UltDecision {
            actor: actor.to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::NextTurn),
            target: None,
            av,
            wave: 1,
            turn_seq: 1,
        };
        let mk_f = |turn_idx: usize, actor: &str, to: &str| ActionFlip {
            turn_idx,
            actor: actor.to_string(),
            av: 90.0,
            wave: 1,
            from: "A".to_string(),
            to: to.to_string(),
        };

        let m_best = mk_m(183.51, 62_429_283.0);
        let m_twin = mk_m(183.51, 62_429_299.0);
        let m_alt = mk_m(184.98, 61_000_000.0);

        let dec_a = vec![mk_h("Sup", 47.9)];
        let flips_a = vec![mk_f(4, "Healer", "战技(E)"), mk_f(5, "Sub", "普攻(A)")];

        // Same outcome bucket is rejected even with different decisions.
        let dec_b = vec![mk_h("Carry", 52.6)];
        assert!(!is_distinct_beam_path(&dec_b, &[], &m_twin, &dec_a, &flips_a, &m_best));

        // Pure prefix extension (both decisions and flips) is rejected.
        let mut dec_ext = dec_a.clone();
        dec_ext.push(mk_h("Carry", 80.0));
        assert!(!is_distinct_beam_path(&dec_ext, &flips_a, &m_alt, &dec_a, &flips_a, &m_best));
        assert!(!is_distinct_beam_path(&dec_a, &flips_a, &m_alt, &dec_ext, &flips_a, &m_best));

        // Empty baseline is a prefix of everything and is rejected.
        assert!(!is_distinct_beam_path(&[], &[], &m_alt, &dec_a, &flips_a, &m_best));

        // Divergent flip set or divergent decision with distinct outcome IS accepted.
        let flips_alt = vec![mk_f(5, "Sub", "普攻(A)")];
        assert!(is_distinct_beam_path(&dec_a, &flips_alt, &m_alt, &dec_a, &flips_a, &m_best));
        assert!(is_distinct_beam_path(&dec_b, &flips_a, &m_alt, &dec_a, &flips_a, &m_best));
    }

    #[test]
    fn test_structural_basin_key_and_frontier_quota() {
        let mk_h = |actor: &str, av: f64| UltDecision {
            actor: actor.to_string(),
            choice: UltChoice::Hold,
            hold_rule: Some(HoldRule::NextTurn),
            target: None,
            av,
            wave: 1,
            turn_seq: 1,
        };
        let mk_c = |actor: &str| UltDecision {
            actor: actor.to_string(),
            choice: UltChoice::Cast,
            hold_rule: None,
            target: None,
            av: 0.0,
            wave: 1,
            turn_seq: 1,
        };
        let mk_f = |turn_idx: usize, actor: &str| ActionFlip {
            turn_idx,
            actor: actor.to_string(),
            av: 50.0,
            wave: 1,
            from: "A".to_string(),
            to: "E".to_string(),
        };

        assert_eq!(
            structural_basin_key(&[mk_c("Sup"), mk_h("Carry", 10.0)], &[mk_f(5, "A"), mk_f(2, "B")]),
            (Some(2), Some("Carry".to_string()))
        );
        assert_eq!(
            structural_basin_key(&[], &[]),
            (None, None)
        );

        let mk_meta = |id: i64,
                       basin_flip: Option<usize>,
                       basin_hold: Option<&str>,
                       hold: bool,
                       flip: bool,
                       anchor: bool| FrontierMeta {
            sig: FrontierKey {
                victory: true,
                av_cents: 10_000 + id * 100,
                w1_bucket: 50,
                dmg_hundreds: id,
                ult_count: 2,
                extra_tag: 0,
            },
            av_bucket: (true, 10_000 + id * 100, 50),
            basin_key: (basin_flip, basin_hold.map(str::to_string)),
            has_flips: basin_flip.is_some(),
            last_was_hold: hold,
            last_was_turn_flip: flip,
            is_anchor_hold: anchor,
            finished: false,
        };

        // 6 top nodes share basin (Some(1), Some("Sup")), plus 3 nodes from distinct basins,
        // plus 1 unflipped pure-hold node at the bottom. With beam_width = 6:
        // basin cap = (6/2).max(2) = 3, so at most 3 of the 6 monopolizers enter the primary pass,
        // leaving 3 slots for the distinct basins (and reserving an unflipped pure-hold slot).
        let metas = vec![
            mk_meta(1, Some(1), Some("Sup"), false, true, false),
            mk_meta(2, Some(1), Some("Sup"), false, true, false),
            mk_meta(3, Some(1), Some("Sup"), false, true, false),
            mk_meta(4, Some(1), Some("Sup"), false, true, false),
            mk_meta(5, Some(1), Some("Sup"), false, true, false),
            mk_meta(6, Some(1), Some("Sup"), false, true, false),
            mk_meta(7, Some(3), Some("Carry"), false, true, false),
            mk_meta(8, Some(4), Some("Healer"), true, false, false),
            mk_meta(9, Some(6), Some("Sub"), true, false, true),
            mk_meta(10, None, Some("Sup"), true, false, true),
        ];
        let picked = prune_frontier_indices(&metas, 6, false);
        assert_eq!(picked.len(), 6);
        let mono_cnt = picked
            .iter()
            .filter(|&&i| metas[i].basin_key == (Some(1), Some("Sup".to_string())))
            .count();
        assert_eq!(mono_cnt, 3, "dominant basin must be capped at beam_width/2");
        assert!(
            picked.iter().any(|&i| !metas[i].has_flips),
            "beam_width >= 4 must preserve at least one unflipped trajectory"
        );
        assert!(picked.iter().any(|&i| metas[i].last_was_hold));
        assert!(picked.iter().any(|&i| metas[i].last_was_turn_flip));
        assert!(picked.iter().any(|&i| metas[i].is_anchor_hold));

        // When distinct basins < beam_width, overflow backfills up to beam_width.
        let small = vec![
            mk_meta(1, Some(1), Some("Sup"), false, true, false),
            mk_meta(2, Some(1), Some("Sup"), false, true, false),
            mk_meta(3, Some(1), Some("Sup"), true, false, false),
            mk_meta(4, Some(1), Some("Sup"), true, false, true),
        ];
        let backfilled = prune_frontier_indices(&small, 4, false);
        assert_eq!(backfilled.len(), 4);
    }
}
