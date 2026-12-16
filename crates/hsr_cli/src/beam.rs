//! State-cloning Beam Search for Ultimate timing optimization.
//!
//! Unlike brittle `(wave, action_index)` delay anchors that can permanently deadlock
//! when hit-energy or turn order shifts by 1 action, this module branches directly on
//! live `TurnSimulator::clone()` states at every Ultimate-ready decision window:
//! - Branch A (`Cast`): fire the ready Ultimate immediately;
//! - Branch B (`Hold`): defer this actor's Ultimate until at least the next turn
//!   (auto-reconsidered after the next turn executes — mathematically deadlock-free).
//!
//! Frontier pruning evaluates each candidate node via a parallel fast rollout
//! (`auto_ult = true` to battle end), which gives exact end-of-battle lookahead and
//! guarantees the returned trajectory is never worse than the `auto_ult = true` baseline.

use crate::freerun::{collect_metrics, compare_rollouts_desc, RolloutMetrics};
use hsr_kernel::priority_table::ActionKind;
use hsr_kernel::simulator::{BattleSummary, TurnSimulator};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cmp::Ordering;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UltChoice {
    Cast,
    Hold,
}

#[derive(Debug, Clone)]
pub struct UltDecision {
    pub actor: String,
    pub choice: UltChoice,
    /// Optional explicit single-ally target for `FriendSelect` ultimates (e.g. Pearl Skill03).
    pub target: Option<String>,
    pub av: f64,
    pub wave: i32,
    #[allow(dead_code)]
    pub turn_seq: usize,
}

#[derive(Debug, Clone)]
pub struct BeamConfig {
    pub beam_width: usize,
    pub max_windows: usize,
    pub av_budget: f64,
    pub max_turns: usize,
    pub workers: usize,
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
        }
    }
}

pub struct BeamSearchResult {
    pub baseline_metrics: RolloutMetrics,
    pub best_metrics: RolloutMetrics,
    pub best_summary: BattleSummary,
    pub best_sim: TurnSimulator,
    pub best_decisions: Vec<UltDecision>,
    pub evaluations: usize,
    pub windows_explored: usize,
    pub elapsed_ms: f64,
}

#[derive(Clone)]
struct BeamNode {
    sim: TurnSimulator,
    decisions: Vec<UltDecision>,
    /// Actors explicitly held at the current step; cleared as soon as any turn or ult executes.
    held_here: FxHashSet<String>,
    turns_taken: usize,
    finished: bool,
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

fn all_ready_unheld_ults(sim: &TurnSimulator, held_here: &FxHashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for e in &sim.world.entities {
        if !e.is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
            && !held_here.contains(&e.name)
            && sim.can_cast_ultimate(&e.name)
        {
            out.push(e.name.clone());
        }
    }
    out
}

fn first_ready_unheld_ult(sim: &TurnSimulator, held_here: &FxHashSet<String>) -> Option<String> {
    all_ready_unheld_ults(sim, held_here).into_iter().next()
}

/// Advance a `BeamNode` with `auto_ult = false` until either:
/// - a living ally is ready to cast Ultimate (and not in `held_here`), returning `Ok(Some(actor))`; or
/// - the battle terminates (victory, defeat, AV budget, or max_turns), returning `Ok(None)`.
fn advance_to_next_ult_window(
    node: &mut BeamNode,
    av_budget: f64,
    max_turns: usize,
) -> Result<Option<String>, String> {
    node.sim.auto_ult = false;
    node.sim.world.auto_ult = false;

    loop {
        if !has_living_side(&node.sim, true) || !has_living_side(&node.sim, false) {
            node.finished = true;
            return Ok(None);
        }
        if let Some(ready_actor) = first_ready_unheld_ult(&node.sim, &node.held_here) {
            return Ok(Some(ready_actor));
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

        // Advance one turn with auto_ult disabled so ult windows are caught explicitly.
        let prev_av = node.sim.world.current_av;
        let prev_wave = node.sim.world.current_wave;
        let prev_actor = node.sim.peek_next_actor();
        if node.sim.step(None, None)?.is_none() {
            node.finished = true;
            return Ok(None);
        }
        node.turns_taken += 1;
        // Clear held ults when time advances, wave changes, or a different actor takes over
        // (avoids burning 10+ beam windows on same-AV multi-press micro-steps like Sparxie Skill21).
        if node.sim.world.current_av > prev_av + 1e-4
            || node.sim.world.current_wave != prev_wave
            || prev_actor != node.sim.peek_next_actor()
        {
            node.held_here.clear();
        }
    }
}

/// Complete a cloned `BeamNode` using fast `auto_ult = true` rollout to battle end.
fn complete_rollout(
    node: &BeamNode,
    policies: &[(String, String)],
    av_budget: f64,
    max_turns: usize,
) -> Result<(RolloutMetrics, BattleSummary, TurnSimulator), String> {
    let t0 = Instant::now();
    let mut sim = node.sim.clone();
    sim.auto_ult = true;
    sim.world.auto_ult = true;
    let remaining = if node.finished {
        0
    } else {
        max_turns.saturating_sub(node.turns_taken).max(1)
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
) -> Result<Vec<(usize, RolloutMetrics, BattleSummary, TurnSimulator)>, String> {
    let n_jobs = workers.max(1).min(candidates.len().max(1));
    if n_jobs <= 1 || candidates.len() <= 1 {
        let mut out = Vec::with_capacity(candidates.len());
        for (idx, node) in candidates.iter().enumerate() {
            let (m, s, sim) = complete_rollout(node, policies, av_budget, max_turns)?;
            out.push((idx, m, s, sim));
        }
        return Ok(out);
    }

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
                    match complete_rollout(&node, policies, av_budget, max_turns) {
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

/// Run state-cloning Beam Search over Ultimate timing for a given `base_sim` and team policies.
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
    let mut root_sim = base_sim.clone();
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
        held_here: FxHashSet::default(),
        turns_taken: 0,
        finished: false,
    };

    // Baseline = standard auto_ult = true rollout from t = 0.
    let (baseline_metrics, mut best_summary, mut best_sim) =
        complete_rollout(&root_node, &policies, cfg.av_budget, cfg.max_turns)?;
    let mut best_metrics = baseline_metrics.clone();
    let mut best_decisions: Vec<UltDecision> = Vec::new();
    let mut evaluations = 1usize;

    let mut frontier: Vec<BeamNode> = vec![root_node];
    let mut windows_explored = 0usize;

    for _ in 0..cfg.max_windows {
        let eff_av_budget = if best_metrics.victory {
            (best_metrics.final_av + 35.0).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };
        let mut next_candidates: Vec<BeamNode> = Vec::new();
        let mut any_branched = false;

        for mut node in frontier {
            if node.finished {
                continue;
            }
            match advance_to_next_ult_window(&mut node, eff_av_budget, cfg.max_turns)? {
                Some(first_actor) => {
                    any_branched = true;
                    let cur_av = node.sim.world.current_av;
                    let cur_wave = node.sim.world.current_wave;
                    let cur_seq = node.sim.turn_log.len();

                    // Branch A: Cast immediately. When 2+ allies are ready at the exact same AV,
                    // branch on casting ANY ready ally first (same-AV ult priority ordering).
                    let ready_actors = all_ready_unheld_ults(&node.sim, &node.held_here);
                    for actor in ready_actors {
                        if has_friend_select_ult(&node.sim, &actor) {
                            let allies = friend_select_ult_allies(&node.sim, &actor);
                            for ally in allies {
                                let mut cast_node = node.clone();
                                if cast_node
                                    .sim
                                    .cast_ultimate(&actor, Some(vec![ally.clone()]))?
                                {
                                    cast_node.held_here.clear();
                                    cast_node.decisions.push(UltDecision {
                                        actor: actor.clone(),
                                        choice: UltChoice::Cast,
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
                            if cast_node.sim.cast_ultimate(&actor, None)? {
                                cast_node.held_here.clear();
                                cast_node.decisions.push(UltDecision {
                                    actor: actor.clone(),
                                    choice: UltChoice::Cast,
                                    target: None,
                                    av: cur_av,
                                    wave: cur_wave,
                                    turn_seq: cur_seq,
                                });
                                next_candidates.push(cast_node);
                            }
                        }
                    }

                    // Branch B: Hold first_actor until at least the next turn executes (never deadlocks).
                    let mut hold_node = node;
                    hold_node.held_here.insert(first_actor.clone());
                    hold_node.decisions.push(UltDecision {
                        actor: first_actor,
                        choice: UltChoice::Hold,
                        target: None,
                        av: cur_av,
                        wave: cur_wave,
                        turn_seq: cur_seq,
                    });
                    next_candidates.push(hold_node);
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
        )?;
        evaluations += scored.len();

        scored.sort_by(|a, b| compare_rollouts_desc(&a.1, &b.1));

        // Track global best finished trajectory across all depths (guaranteed >= baseline).
        if let Some((best_idx, m, sum, sim)) = scored.first() {
            if compare_rollouts_desc(m, &best_metrics) == Ordering::Less {
                best_metrics = m.clone();
                best_summary = sum.clone();
                best_sim = sim.clone();
                best_decisions = next_candidates[*best_idx].decisions.clone();
            }
        }

        if let Some(cb) = on_window.as_deref_mut() {
            if !cb(windows_explored, cfg.max_windows, evaluations, &best_metrics) {
                break;
            }
        }

        // Deduplicate frontier by outcome signature so diverse lines survive pruning.
        let mut seen_sigs: FxHashSet<(bool, i64, i64, usize)> = FxHashSet::default();
        let mut pruned: Vec<BeamNode> = Vec::with_capacity(beam_width);
        let mut best_hold_fallback: Option<usize> = None;
        for (idx, m, _, _) in &scored {
            if next_candidates[*idx].finished {
                continue;
            }
            let is_hold = next_candidates[*idx]
                .decisions
                .last()
                .is_some_and(|d| d.choice == UltChoice::Hold);
            if is_hold && best_hold_fallback.is_none() {
                best_hold_fallback = Some(*idx);
            }
            if pruned.len() >= beam_width {
                continue;
            }
            let sig = (
                m.victory,
                (m.final_av * 100.0).round() as i64,
                (m.player_damage / 10.0).round() as i64,
                m.ult_count,
            );
            if seen_sigs.insert(sig) {
                pruned.push(next_candidates[*idx].clone());
            }
        }
        // Preserve at least one Hold branch when beam_width >= 2 so multi-turn ult holds
        // (waiting for break / phase transition / ally buff ult) can survive pruning.
        if beam_width >= 2
            && !pruned.is_empty()
            && !pruned.iter().any(|n| {
                n.decisions
                    .last()
                    .is_some_and(|d| d.choice == UltChoice::Hold)
            })
        {
            if let Some(h_idx) = best_hold_fallback {
                if pruned.len() >= beam_width {
                    pruned.pop();
                }
                pruned.push(next_candidates[h_idx].clone());
            }
        }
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
    let pol = e.policy.trim().to_ascii_uppercase();
    let want_skill = if pol.is_empty() || pol == "ALWAYS_SKILL" || pol == "E" {
        true
    } else if pol == "ALWAYS_BASIC" || pol == "A" {
        false
    } else {
        let bytes = pol.as_bytes();
        let ch = bytes[e.policy_index % bytes.len()] as char;
        ch == 'E'
    };
    if want_skill && sim.world.sp.current_sp > 0 {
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

/// Parallel coordinate-descent per-action `E <-> A` local refinement on top of a Beam winner.
/// Clones the live `TurnSimulator` right before each controllable player turn, flips `Skill <-> Basic`,
/// and evaluates all candidate flips in parallel with Branch & Bound `best_av` early stopping.
pub fn refine_per_action_ea(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    ult_decisions: &[UltDecision],
    initial_best: (RolloutMetrics, BattleSummary, TurnSimulator),
    cfg: &BeamConfig,
    max_rounds: usize,
) -> Result<PerActionRefineResult, String> {
    let t0 = Instant::now();
    let (mut best_metrics, mut best_summary, mut best_sim) = initial_best;
    let mut action_overrides: FxHashMap<usize, ActionKind> = FxHashMap::default();
    let mut flips: Vec<ActionFlip> = Vec::new();
    let mut total_evals = 0usize;

    for _round in 0..max_rounds.max(1) {
        let mut sim = base_sim.clone();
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
        let mut held_here: FxHashSet<String> = FxHashSet::default();
        let mut player_turn_idx = 0usize;
        let mut turns_taken = 0usize;

        // (player_turn_idx, actor, av, wave, orig_kind, alt_kind, turns_taken, cloned_sim)
        let mut candidates: Vec<(usize, String, f64, i32, ActionKind, ActionKind, usize, TurnSimulator)> =
            Vec::new();

        let replay_budget = if best_metrics.victory {
            (best_metrics.final_av + 1.0).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };

        while turns_taken < cfg.max_turns && candidates.len() < 48 {
            if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
                break;
            }
            if dec_cursor < ult_decisions.len() {
                sim.auto_ult = false;
                sim.world.auto_ult = false;
                let mut ult_guard = 0usize;
                while dec_cursor < ult_decisions.len() && ult_guard < 32 {
                    ult_guard += 1;
                    let Some(ready_actor) = first_ready_unheld_ult(&sim, &held_here) else {
                        break;
                    };
                    let d = &ult_decisions[dec_cursor];
                    if d.actor == ready_actor {
                        dec_cursor += 1;
                        if d.choice == UltChoice::Cast {
                            let tgt = d.target.as_ref().map(|t| vec![t.clone()]);
                            if sim.cast_ultimate(&ready_actor, tgt)? {
                                held_here.clear();
                            } else {
                                held_here.insert(ready_actor);
                            }
                        } else {
                            held_here.insert(ready_actor);
                        }
                    } else {
                        if sim.cast_ultimate(&ready_actor, None)? {
                            held_here.clear();
                        } else {
                            held_here.insert(ready_actor);
                        }
                    }
                }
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

            if let Some(ref actor) = next_actor {
                if is_controllable_player_avatar(&sim, actor) {
                    let cur_kind = action_overrides
                        .get(&player_turn_idx)
                        .copied()
                        .unwrap_or_else(|| infer_default_player_action(&sim, actor));
                    cur_override = action_overrides.get(&player_turn_idx).copied();

                    let alt_kind = match cur_kind {
                        ActionKind::Skill => Some(ActionKind::Basic),
                        ActionKind::Basic if sim.world.sp.current_sp > 0 => Some(ActionKind::Skill),
                        _ => None,
                    };
                    if let Some(alt) = alt_kind {
                        candidates.push((
                            player_turn_idx,
                            actor.clone(),
                            sim.peek_landing_av(),
                            sim.world.current_wave,
                            cur_kind,
                            alt,
                            turns_taken,
                            sim.clone(),
                        ));
                    }
                    player_turn_idx += 1;
                }
            }

            let prev_av = sim.world.current_av;
            let prev_wave = sim.world.current_wave;
            if sim.step(cur_override, None)?.is_none() {
                break;
            }
            turns_taken += 1;
            if sim.world.current_av > prev_av + 1e-4
                || sim.world.current_wave != prev_wave
                || next_actor != sim.peek_next_actor()
            {
                held_here.clear();
            }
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
        let work_queue: Mutex<
            Vec<(usize, String, f64, i32, ActionKind, ActionKind, usize, TurnSimulator)>,
        > = Mutex::new(candidates);
        let scored: Mutex<Vec<(usize, String, f64, i32, ActionKind, ActionKind, RolloutMetrics, BattleSummary, TurnSimulator)>> =
            Mutex::new(Vec::new());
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
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let item = { work_queue.lock().unwrap().pop() };
                        let Some((t_idx, actor, av, wave, orig_k, alt_k, t_done, mut csim)) = item
                        else {
                            break;
                        };
                        let t_s = Instant::now();
                        csim.auto_ult = true;
                        csim.world.auto_ult = true;
                        if let Err(e) = csim.step(Some(alt_k), None) {
                            let mut eg = first_err.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(e);
                            }
                            break;
                        }
                        let dyn_budget =
                            f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                .min(cfg.av_budget);
                        let rem_turns = cfg.max_turns.saturating_sub(t_done + 1).max(1);
                        match csim.run_until_av(dyn_budget, rem_turns) {
                            Ok(sum) => {
                                if sum.victory {
                                    let nc = (sum.final_av + 0.05).min(cfg.av_budget);
                                    let prev =
                                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed));
                                    if nc < prev {
                                        cutoff_bits.store(nc.to_bits(), AtomicOrdering::Relaxed);
                                    }
                                }
                                let ems = t_s.elapsed().as_secs_f64() * 1000.0;
                                let m = collect_metrics(&csim, &sum, policies.to_vec(), ems);
                                scored.lock().unwrap().push((
                                    t_idx, actor, av, wave, orig_k, alt_k, m, sum, csim,
                                ));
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
        results.sort_by(|a, b| compare_rollouts_desc(&a.6, &b.6));

        let Some((t_idx, actor, av, wave, orig_k, alt_k, m, sum, csim)) =
            results.into_iter().next()
        else {
            break;
        };

        if compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
            action_overrides.insert(t_idx, alt_k);
            flips.push(ActionFlip {
                turn_idx: t_idx,
                actor,
                av,
                wave,
                from: action_label(orig_k).to_string(),
                to: action_label(alt_k).to_string(),
            });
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
    sim.skill_sets.get(actor).is_some_and(|ss| {
        !ss.ult_ability.is_empty()
            && ss
                .skill_target_infos
                .get(&ss.ult_ability)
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

    let mut combos: Vec<Vec<(String, String)>> = vec![Vec::new()];
    for sup in &support_actors {
        let allies = friend_select_allies(&prep_sim, sup);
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
    let init_cut = if baseline.victory {
        (baseline.final_av + 0.05).min(cfg.av_budget)
    } else {
        cfg.av_budget
    };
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
                    let dyn_budget =
                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                            .min(cfg.av_budget);
                    match csim.run_until_av(dyn_budget, cfg.max_turns) {
                        Ok(summary) => {
                            let m = collect_metrics(
                                &csim,
                                &summary,
                                policies.to_vec(),
                                t_s.elapsed().as_secs_f64() * 1000.0,
                            );
                            if m.victory {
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
    pub best_metrics: RolloutMetrics,
    pub evaluations: usize,
    pub elapsed_ms: f64,
}

/// Fast 4-eval parallel sweep of team-wide `enemy_target_policy` (`unbroken`, `broken`,
/// `lowest_hp`, `center`) against the default `boss` focus BEFORE Beam Search.
pub fn sweep_enemy_target_policy(
    base_sim: &TurnSimulator,
    policies: &[(String, String)],
    baseline: &RolloutMetrics,
    cfg: &BeamConfig,
) -> Result<EnemyTargetSweepResult, String> {
    let t0 = Instant::now();
    let mut prep_sim = base_sim.clone();
    for (name, pol) in policies {
        if let Some(e) = prep_sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    if !prep_sim.battle_started {
        prep_sim.start_battle(false)?;
    }

    let modes: Vec<&'static str> = vec!["unbroken", "broken", "lowest_hp", "center"];
    let total_evals = modes.len();
    let init_cut = if baseline.victory {
        (baseline.final_av + 0.05).min(cfg.av_budget)
    } else {
        cfg.av_budget
    };
    let cutoff_bits = AtomicU64::new(init_cut.to_bits());
    let work_queue: Mutex<Vec<&'static str>> = Mutex::new(modes);
    let scored: Mutex<Vec<(&'static str, RolloutMetrics)>> = Mutex::new(Vec::new());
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
                    let Some(mode) = ({ work_queue.lock().unwrap().pop() }) else {
                        break;
                    };
                    let t_s = Instant::now();
                    let mut csim = worker_base.clone();
                    for e in &mut csim.world.entities {
                        if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                            e.enemy_target_policy = Some(mode.to_string());
                        }
                    }
                    csim.auto_ult = true;
                    csim.world.auto_ult = true;
                    let dyn_budget =
                        f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                            .min(cfg.av_budget);
                    match csim.run_until_av(dyn_budget, cfg.max_turns) {
                        Ok(summary) => {
                            let m = collect_metrics(
                                &csim,
                                &summary,
                                policies.to_vec(),
                                t_s.elapsed().as_secs_f64() * 1000.0,
                            );
                            if m.victory {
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
                            scored.lock().unwrap().push((mode, m));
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
    results.sort_by(|a, b| compare_rollouts_desc(&a.1, &b.1));
    let mut best_policy: Option<String> = None;
    let mut best_metrics = baseline.clone();
    if let Some((mode, m)) = results.into_iter().next() {
        let meaningful_gain = (m.victory && !best_metrics.victory)
            || (m.victory && best_metrics.victory && m.final_av + 0.05 < best_metrics.final_av)
            || (!m.victory
                && !best_metrics.victory
                && !m.defeat
                && m.player_damage > best_metrics.player_damage * 1.01);
        if meaningful_gain && compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
            best_policy = Some(mode.to_string());
            best_metrics = m;
        }
    }

    Ok(EnemyTargetSweepResult {
        best_policy,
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

    // Stage A: Global default_ally_target sweep for each FriendSelect support.
    let mut best_defaults: FxHashMap<String, String> = FxHashMap::default();
    for sup in &support_actors {
        let allies = friend_select_allies(&prep_sim, sup);
        if allies.len() <= 1 {
            continue;
        }
        let init_cut = if best_metrics.victory {
            (best_metrics.final_av + 0.05).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };
        let cutoff_bits = AtomicU64::new(init_cut.to_bits());
        let work_queue: Mutex<Vec<String>> = Mutex::new(allies);
        let scored: Mutex<Vec<(String, RolloutMetrics, BattleSummary, TurnSimulator)>> =
            Mutex::new(Vec::new());
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let n_jobs = cfg.workers.max(1).min(4);

        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let work_queue = &work_queue;
                let scored = &scored;
                let first_err = &first_err;
                let cutoff_bits = &cutoff_bits;
                let worker_base = prep_sim.clone();
                let defaults_ref = &best_defaults;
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
                        let dyn_budget =
                            f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                .min(cfg.av_budget);
                        // Replay Beam ult decisions if any, then auto_ult to end.
                        let mut dec_cursor = 0usize;
                        let mut held_here: FxHashSet<String> = FxHashSet::default();
                        let mut turns_taken = 0usize;
                        let mut err_opt: Option<String> = None;
                        while dec_cursor < ult_decisions.len() && turns_taken < cfg.max_turns {
                            if !has_living_side(&csim, true) || !has_living_side(&csim, false) {
                                break;
                            }
                            csim.auto_ult = false;
                            csim.world.auto_ult = false;
                            let mut ult_guard = 0usize;
                            while dec_cursor < ult_decisions.len() && ult_guard < 32 {
                                ult_guard += 1;
                                let Some(ready_actor) = first_ready_unheld_ult(&csim, &held_here) else {
                                    break;
                                };
                                let d = &ult_decisions[dec_cursor];
                                if d.actor == ready_actor {
                                    dec_cursor += 1;
                                    if d.choice == UltChoice::Cast {
                                        let tgt = d.target.as_ref().map(|t| vec![t.clone()]);
                                        match csim.cast_ultimate(&ready_actor, tgt) {
                                            Ok(true) => held_here.clear(),
                                            Ok(false) => {
                                                held_here.insert(ready_actor);
                                            }
                                            Err(e) => {
                                                err_opt = Some(e);
                                                break;
                                            }
                                        }
                                    } else {
                                        held_here.insert(ready_actor);
                                    }
                                } else {
                                    match csim.cast_ultimate(&ready_actor, None) {
                                        Ok(true) => held_here.clear(),
                                        Ok(false) => {
                                            held_here.insert(ready_actor);
                                        }
                                        Err(e) => {
                                            err_opt = Some(e);
                                            break;
                                        }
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
                            match csim.step(None, None) {
                                Ok(Some(_)) => {
                                    turns_taken += 1;
                                    if csim.world.current_av > prev_av + 1e-4
                                        || csim.world.current_wave != prev_wave
                                        || prev_actor != csim.peek_next_actor()
                                    {
                                        held_here.clear();
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    err_opt = Some(e);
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
                        let rem = cfg.max_turns.saturating_sub(turns_taken).max(1);
                        match csim.run_until_av(dyn_budget, rem) {
                            Ok(sum) => {
                                if sum.victory {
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

    // Stage B: Per-ult FriendSelect target override sweep.
    let ult_supports: FxHashSet<String> = support_actors
        .iter()
        .filter(|a| has_friend_select_ult(&prep_sim, a))
        .cloned()
        .collect();
    if !ult_supports.is_empty() {
        let mut sim = prep_sim.clone();
        for (k, v) in &best_defaults {
            if let Some(e) = sim.world.get_entity_mut(k) {
                e.default_ally_target = Some(v.clone());
            }
        }
        let replay_budget = if best_metrics.victory {
            (best_metrics.final_av + 1.0).min(cfg.av_budget)
        } else {
            cfg.av_budget
        };
        let mut dec_cursor = 0usize;
        let mut held_here: FxHashSet<String> = FxHashSet::default();
        let mut turns_taken = 0usize;
        let mut ult_counts: FxHashMap<String, usize> = FxHashMap::default();
        // (actor, ult_nth, av, wave, target_ally, turns_taken, cloned_sim)
        let mut candidates: Vec<(String, usize, f64, i32, String, usize, TurnSimulator)> =
            Vec::new();

        sim.auto_ult = false;
        sim.world.auto_ult = false;
        while turns_taken < cfg.max_turns && candidates.len() < 36 {
            if !has_living_side(&sim, true) || !has_living_side(&sim, false) {
                break;
            }
            let mut ult_guard = 0usize;
            while ult_guard < 32 {
                ult_guard += 1;
                let Some(ready_actor) = first_ready_unheld_ult(&sim, &held_here) else {
                    break;
                };
                let mut should_cast = true;
                let mut explicit_tgt: Option<String> = None;
                if dec_cursor < ult_decisions.len() && ult_decisions[dec_cursor].actor == ready_actor
                {
                    should_cast = ult_decisions[dec_cursor].choice == UltChoice::Cast;
                    explicit_tgt = ult_decisions[dec_cursor].target.clone();
                    dec_cursor += 1;
                }
                if should_cast {
                    if ult_supports.contains(&ready_actor) {
                        let nth = {
                            let c = ult_counts.entry(ready_actor.clone()).or_insert(0);
                            *c += 1;
                            *c
                        };
                        let allies = friend_select_ult_allies(&sim, &ready_actor);
                        let cur_def = explicit_tgt.as_deref().unwrap_or_else(|| {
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
                                    sim.clone(),
                                ));
                            }
                        }
                    }
                    let tgt_arg = explicit_tgt.map(|t| vec![t]);
                    if sim.cast_ultimate(&ready_actor, tgt_arg)? {
                        held_here.clear();
                    } else {
                        held_here.insert(ready_actor);
                    }
                } else {
                    held_here.insert(ready_actor);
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
            if sim.step(None, None)?.is_none() {
                break;
            }
            turns_taken += 1;
            if sim.world.current_av > prev_av + 1e-4
                || sim.world.current_wave != prev_wave
                || prev_actor != sim.peek_next_actor()
            {
                held_here.clear();
            }
        }

        if !candidates.is_empty() {
            let init_cut = if best_metrics.victory {
                (best_metrics.final_av + 0.05).min(cfg.av_budget)
            } else {
                cfg.av_budget
            };
            let cutoff_bits = AtomicU64::new(init_cut.to_bits());
            let n_jobs = cfg.workers.max(1).min(candidates.len());
            let work_queue = Mutex::new(candidates);
            let scored: Mutex<Vec<(String, usize, f64, i32, String, RolloutMetrics, BattleSummary, TurnSimulator)>> =
                Mutex::new(Vec::new());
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
                            if first_err.lock().unwrap().is_some() {
                                break;
                            }
                            let Some((actor, nth, av, wave, ally, t_done, mut csim)) =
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
                            csim.auto_ult = true;
                            csim.world.auto_ult = true;
                            let dyn_budget =
                                f64::from_bits(cutoff_bits.load(AtomicOrdering::Relaxed))
                                    .min(cfg.av_budget);
                            let rem = cfg.max_turns.saturating_sub(t_done).max(1);
                            match csim.run_until_av(dyn_budget, rem) {
                                Ok(sum) => {
                                    if sum.victory {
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
            if let Some((actor, nth, av, wave, ally, m, sum, csim)) = results.into_iter().next() {
                if compare_rollouts_desc(&m, &best_metrics) == Ordering::Less {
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
                }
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
                let Some(gc) = find_golden_case("battle_20261207_045951") else {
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
}
