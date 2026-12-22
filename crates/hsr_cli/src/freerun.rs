//! Pure-Rust free-run battle simulator, parallel rotation policy search, and throughput benchmark.

use hsr_data::{AbilityIndex, GameDataLoader};
use hsr_kernel::builder::{build_battle, BattleSetupSpec};
use hsr_kernel::damage::CritMode;
use hsr_kernel::simulator::TurnSimulator;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Normalize a rotation policy preset or explicit `E`/`A` cycle string.
pub fn normalize_policy(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty policy string".to_string());
    }
    let preset = match trimmed.to_ascii_lowercase().as_str() {
        "skill" => Some("E"),
        "basic" => Some("A"),
        "skill-every-2" => Some("EA"),
        "skill-every-3" => Some("EAA"),
        "basic-every-2" => Some("AE"),
        "basic-every-3" => Some("AEA"),
        "s" | "smart" | "smart-support" | "smart_support" | "support" => Some("S"),
        _ => None,
    };
    if let Some(p) = preset {
        return Ok(p.to_string());
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.bytes().all(|b| b == b'E' || b == b'A') {
        Ok(upper)
    } else {
        Err(format!(
            "invalid policy '{trimmed}': expected preset (skill/basic/skill-every-2/skill-every-3/basic-every-2/basic-every-3) or E/A sequence"
        ))
    }
}

fn parse_crit_mode(raw: &str) -> Result<CritMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "expected" | "exp" => Ok(CritMode::Expected),
        "always" | "crit" => Ok(CritMode::Always),
        "never" | "nocrit" => Ok(CritMode::Never),
        other => Err(format!(
            "invalid --crit '{other}': expected expected, always, or never"
        )),
    }
}

/// Match a user-supplied `--policy Name=X` key against a team member list.
fn resolve_member_name(team_names: &[String], query: &str) -> Result<String, String> {
    let q = query.trim();
    if let Some(exact) = team_names.iter().find(|n| n.as_str() == q) {
        return Ok(exact.clone());
    }
    let q_low = q.to_ascii_lowercase();
    if let Some(ci) = team_names.iter().find(|n| n.to_ascii_lowercase() == q_low) {
        return Ok(ci.clone());
    }
    let matches: Vec<&String> = team_names
        .iter()
        .filter(|n| n.to_ascii_lowercase().contains(&q_low))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => Err(format!(
            "unknown team member '{q}'; available: {}",
            team_names.join(", ")
        )),
        _ => Err(format!(
            "ambiguous team member '{q}'; matched: {}",
            matches.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Build the cartesian product of candidate policies across `team_names`,
/// pinning any member present in `pinned`.
pub fn generate_policy_grid(
    team_names: &[String],
    candidates: &[String],
    pinned: &BTreeMap<String, String>,
) -> Vec<Vec<(String, String)>> {
    let mut grid: Vec<Vec<(String, String)>> = vec![Vec::with_capacity(team_names.len())];
    for name in team_names {
        let choices: Vec<String> = if let Some(fixed) = pinned.get(name) {
            vec![fixed.clone()]
        } else {
            candidates.to_vec()
        };
        let mut next = Vec::with_capacity(grid.len() * choices.len());
        for prefix in &grid {
            for ch in &choices {
                let mut row = prefix.clone();
                row.push((name.clone(), ch.clone()));
                next.push(row);
            }
        }
        grid = next;
    }
    grid
}

#[derive(Debug, Clone)]
pub struct RolloutMetrics {
    pub policies: Vec<(String, String)>,
    pub victory: bool,
    pub defeat: bool,
    pub final_av: f64,
    pub final_cycle: i32,
    pub final_wave: i32,
    /// AV at which each completed wave transitioned (e.g. `[47.87]` when Wave 1 cleared at 47.87 AV).
    pub wave_clear_avs: Vec<f64>,
    /// Total remaining living enemy HP ratio in `[0.0, 1.0]` (`0.0` on victory).
    pub remaining_enemy_hp_ratio: f64,
    pub total_turns: i64,
    pub total_actions: u64,
    pub ult_count: usize,
    pub player_damage: f64,
    pub player_hits: usize,
    pub total_damage: f64,
    pub dpav100: f64,
    pub by_actor_damage: BTreeMap<String, f64>,
    pub elapsed_ms: f64,
}

/// Returns `true` iff a secondary-target rollout strictly improves clear status,
/// clear AV (beyond `0.05` slack), or timeout wave/HP progress over `incumbent`.
/// Equal-AV damage or intermediate-wave ties never evict the primary target.
fn is_strict_target_improvement(cand: &RolloutMetrics, incumbent: &RolloutMetrics) -> bool {
    if cand.victory != incumbent.victory {
        return cand.victory;
    }
    if cand.defeat != incumbent.defeat {
        return !cand.defeat;
    }
    if cand.victory && incumbent.victory {
        return cand.final_av + 0.05 < incumbent.final_av;
    }
    if !cand.victory && !incumbent.victory && !cand.defeat && !incumbent.defeat {
        if cand.final_wave != incumbent.final_wave {
            return cand.final_wave > incumbent.final_wave;
        }
        return cand.remaining_enemy_hp_ratio + 1e-4 < incumbent.remaining_enemy_hp_ratio;
    }
    false
}

/// Builds a compact deduped policy subset for secondary-target coupled probes:
/// first up to `heuristic_cap` heuristic-ordered policies, unioned with up to
/// `ranked_cap` top Phase-1 policies.
fn build_compact_coupled_probe_grid(
    heuristic_grid: &[Vec<(String, String)>],
    ranked_entries: &[(RolloutMetrics, Vec<(String, String)>)],
    heuristic_cap: usize,
    ranked_cap: usize,
) -> Vec<Vec<(String, String)>> {
    let mut alt_grid: Vec<Vec<(String, String)>> =
        heuristic_grid.iter().take(heuristic_cap).cloned().collect();
    for (m, _) in ranked_entries.iter().take(ranked_cap) {
        if !alt_grid.contains(&m.policies) {
            alt_grid.push(m.policies.clone());
        }
    }
    alt_grid
}

/// Floating-point AV tolerance (0.001 AV) so sub-millisecond AV noise never overrides
/// earlier wave clears or higher damage.
pub const AV_TIE_EPS: f64 = 1e-3;

/// Selects up to `limit` diverse seeds from sorted `ranked` rollouts:
/// always keeps `ranked[0]`; Pass 1 picks distinct `(victory, av_cents)` outcomes;
/// Pass 2 falls back to candidates differing in >= 2 member policies;
/// Pass 3 falls back to distinct `(victory, av_cents, dmg_100)` signatures.
fn select_diverse_seeds<'a>(
    ranked: &'a [RolloutMetrics],
    limit: usize,
    profile: &crate::solver::CompositeProfile,
) -> Vec<&'a RolloutMetrics> {
    if ranked.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut seeds: Vec<&'a RolloutMetrics> = vec![&ranked[0]];
    if limit == 1 {
        return seeds;
    }
    let sig_of = |m: &RolloutMetrics| {
        (
            m.victory,
            (m.final_av * 100.0).round() as i64,
            (m.player_damage / 100.0).round() as i64,
        )
    };
    let mut seen_sigs: FxHashSet<(bool, i64, i64)> = FxHashSet::default();
    seen_sigs.insert(sig_of(&ranked[0]));

    // Pass 0 (profile-guided): if an active ArchetypeProfile assigns positive `seed_bias` to a
    // strong near-contender with a distinct policy, prioritize it as a diverse seed.
    let mut biased: Vec<(i32, usize, &'a RolloutMetrics)> = ranked
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(idx, cand)| {
            let bias = profile.seed_bias(&cand.policies);
            if bias <= 0 {
                return None;
            }
            let near_contender = if ranked[0].victory {
                cand.final_av <= ranked[0].final_av + 25.0
            } else {
                cand.final_wave >= ranked[0].final_wave
            };
            near_contender.then_some((bias, idx, cand))
        })
        .collect();
    biased.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, cand) in biased {
        if seeds.len() >= limit {
            break;
        }
        let sig = sig_of(cand);
        if seen_sigs.insert(sig) {
            seeds.push(cand);
        }
    }

    // Pass 1: strictly distinct (victory, av_cents) outcomes, preferring candidates with
    // >= 2-slot policy distance from existing seeds (falling back to >= 1 if none exist).
    let policy_distance = |a: &[(String, String)], b: &[(String, String)]| {
        a.iter().zip(b.iter()).filter(|(x, y)| x != y).count()
    };
    for min_pol_dist in [2usize, 1usize] {
        for cand in ranked.iter().skip(1) {
            if seeds.len() >= limit {
                break;
            }
            let cand_av = (cand.victory, (cand.final_av * 100.0).round() as i64);
            let distinct_av = seeds
                .iter()
                .all(|s| (s.victory, (s.final_av * 100.0).round() as i64) != cand_av);
            let diverse_pol = seeds
                .iter()
                .all(|s| policy_distance(&cand.policies, &s.policies) >= min_pol_dist);
            if distinct_av && diverse_pol {
                seen_sigs.insert(sig_of(cand));
                seeds.push(cand);
            }
        }
    }

    // Pass 2: fallback to >= 2 differing member policies (not already in seen_sigs).
    if seeds.len() < limit {
        for cand in ranked.iter().skip(1) {
            if seeds.len() >= limit {
                break;
            }
            let sig = sig_of(cand);
            if seen_sigs.contains(&sig) {
                continue;
            }
            let diverse_pol = seeds.iter().all(|s| {
                cand.policies
                    .iter()
                    .zip(s.policies.iter())
                    .filter(|(a, b)| a != b)
                    .count()
                    >= 2
            });
            if diverse_pol {
                seen_sigs.insert(sig);
                seeds.push(cand);
            }
        }
    }

    // Pass 3: final fallback to distinct (victory, av_cents, dmg_100) signatures.
    if seeds.len() < limit {
        for cand in ranked.iter().skip(1) {
            if seeds.len() >= limit {
                break;
            }
            if seen_sigs.insert(sig_of(cand)) {
                seeds.push(cand);
            }
        }
    }
    seeds
}

/// Rank two rollouts:
/// 1. victory > timeout > defeat
/// 2. on victory: faster `final_av` (with `AV_TIE_EPS`), then faster intermediate `wave_clear_avs`, then higher `player_damage`
/// 3. on timeout: higher `final_wave`, then lower `remaining_enemy_hp_ratio`, then higher `player_damage`
pub fn compare_rollouts_desc(a: &RolloutMetrics, b: &RolloutMetrics) -> Ordering {
    b.victory
        .cmp(&a.victory)
        .then_with(|| a.defeat.cmp(&b.defeat))
        .then_with(|| {
            if a.victory && b.victory {
                if (a.final_av - b.final_av).abs() > AV_TIE_EPS {
                    return a
                        .final_av
                        .partial_cmp(&b.final_av)
                        .unwrap_or(Ordering::Equal);
                }
                for (&wa, &wb) in a.wave_clear_avs.iter().zip(b.wave_clear_avs.iter()) {
                    if (wa - wb).abs() > AV_TIE_EPS {
                        return wa.partial_cmp(&wb).unwrap_or(Ordering::Equal);
                    }
                }
                Ordering::Equal
            } else if !a.victory && !b.victory && !a.defeat && !b.defeat {
                b.final_wave.cmp(&a.final_wave).then_with(|| {
                    if (a.remaining_enemy_hp_ratio - b.remaining_enemy_hp_ratio).abs() > 1e-4 {
                        a.remaining_enemy_hp_ratio
                            .partial_cmp(&b.remaining_enemy_hp_ratio)
                            .unwrap_or(Ordering::Equal)
                    } else {
                        Ordering::Equal
                    }
                })
            } else {
                Ordering::Equal
            }
        })
        .then_with(|| {
            b.player_damage
                .partial_cmp(&a.player_damage)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| {
            // Deterministic tie-breaker: prefer shorter, more active explicit policies (E > A > S > EA > EAA)
            // so equal-AV/damage rollouts never depend on worker completion order or let adaptive "S" displace "E".
            let rank_key = |p: &str| -> (usize, bool) { (p.len(), p == "S") };
            for ((_, pa), (_, pb)) in a.policies.iter().zip(b.policies.iter()) {
                let ord = rank_key(pa).cmp(&rank_key(pb)).then_with(|| pb.cmp(pa));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.policies.len().cmp(&b.policies.len())
        })
}

pub(crate) fn collect_metrics(
    sim: &TurnSimulator,
    summary: &hsr_kernel::simulator::BattleSummary,
    policies: Vec<(String, String)>,
    elapsed_ms: f64,
) -> RolloutMetrics {
    let (player_damage, player_hits, by_actor_damage, ult_count, wave_clear_avs) =
        if sim.world.score_only {
            let mut by_actor: BTreeMap<String, f64> = BTreeMap::new();
            for (k, &v) in &sim.world.score_by_actor_damage {
                by_actor.insert(k.clone(), v);
            }
            (
                sim.world.score_player_damage,
                sim.world.score_player_hits,
                by_actor,
                sim.world.score_ult_count,
                sim.world.score_wave_clear_avs.clone(),
            )
        } else {
            let mut non_player: FxHashSet<&str> = FxHashSet::default();
            for e in &sim.world.entities {
                if e.is_enemy || e.is_countdown {
                    non_player.insert(e.name.as_str());
                }
            }
            for name in &sim.world.removed_non_player_names {
                non_player.insert(name.as_str());
            }
            let mut player_damage = 0.0_f64;
            let mut player_hits = 0usize;
            let mut by_actor_damage: BTreeMap<String, f64> = BTreeMap::new();
            for rec in &sim.world.damage_log {
                if non_player.contains(rec.attacker_id.as_str()) {
                    continue;
                }
                player_damage += rec.breakdown.final_damage;
                player_hits += 1;
                *by_actor_damage
                    .entry(rec.attacker_id.clone())
                    .or_insert(0.0) += rec.breakdown.final_damage;
            }
            let ult_count = sim
                .turn_log
                .iter()
                .filter(|t| t.action_kind == "Ultimate")
                .count();
            let mut wave_clear_avs: Vec<f64> = Vec::new();
            let mut prev_wave: Option<i32> = None;
            let mut prev_av = 0.0_f64;
            for ev in &sim.turn_log {
                if let Some(pw) = prev_wave {
                    if ev.wave > pw {
                        wave_clear_avs.push(prev_av);
                    }
                }
                prev_wave = Some(ev.wave);
                prev_av = ev.av;
            }
            (
                player_damage,
                player_hits,
                by_actor_damage,
                ult_count,
                wave_clear_avs,
            )
        };
    let remaining_enemy_hp_ratio = if summary.victory {
        0.0
    } else {
        let mut cur_hp = 0.0_f64;
        let mut max_hp = 0.0_f64;
        for e in &sim.world.entities {
            if e.is_enemy
                && !e.is_countdown
                && !e.is_battle_event
                && !e.is_stage_controller
                && !e.is_unselectable
                && !e.is_departed
                && e.base_max_hp > 0.0
            {
                cur_hp += e.current_hp.max(0.0);
                max_hp += e.base_max_hp;
            }
        }
        if max_hp > 1e-6 {
            (cur_hp / max_hp).clamp(0.0, 1.0)
        } else {
            1.0
        }
    };
    let dpav100 = if summary.final_av > 1e-6 {
        player_damage / summary.final_av * 100.0
    } else {
        player_damage
    };
    RolloutMetrics {
        policies,
        victory: summary.victory,
        defeat: summary.defeat,
        final_av: summary.final_av,
        final_cycle: summary.final_cycle,
        final_wave: summary.final_wave,
        wave_clear_avs,
        remaining_enemy_hp_ratio,
        total_turns: summary.total_turns,
        total_actions: summary.total_actions,
        ult_count,
        player_damage,
        player_hits,
        total_damage: summary.total_damage,
        dpav100,
        by_actor_damage,
        elapsed_ms,
    }
}

pub(crate) fn evaluate_cloned_rollout(
    base_sim: &TurnSimulator,
    policies: Vec<(String, String)>,
    max_av: f64,
    max_turns: usize,
) -> Result<(RolloutMetrics, TurnSimulator), String> {
    evaluate_cloned_rollout_mode(base_sim, policies, max_av, max_turns, false)
}

pub(crate) fn evaluate_cloned_rollout_score_only(
    base_sim: &TurnSimulator,
    policies: Vec<(String, String)>,
    max_av: f64,
    max_turns: usize,
) -> Result<RolloutMetrics, String> {
    evaluate_cloned_rollout_mode(base_sim, policies, max_av, max_turns, true).map(|(m, _)| m)
}

fn evaluate_cloned_rollout_mode(
    base_sim: &TurnSimulator,
    policies: Vec<(String, String)>,
    max_av: f64,
    max_turns: usize,
    score_only: bool,
) -> Result<(RolloutMetrics, TurnSimulator), String> {
    let t0 = Instant::now();
    let mut sim = base_sim.clone();
    if score_only {
        sim.enable_score_only();
    }
    for (name, pol) in &policies {
        if let Some(e) = sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    let summary = sim.run_until_av(max_av, max_turns)?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let metrics = collect_metrics(&sim, &summary, policies, elapsed_ms);
    Ok((metrics, sim))
}

#[derive(Debug)]
pub struct FreerunArgs {
    pub config: Option<PathBuf>,
    pub dump_config: Option<PathBuf>,
    pub av: Option<f64>,
    pub max_turns: usize,
    pub crit: CritMode,
    pub auto_ult: bool,
    pub policy_overrides: Vec<(String, String)>,
    pub timeline: bool,
    pub json_out: Option<PathBuf>,
    pub auto: bool,
    pub budget_secs: Option<f64>,
    pub optimize_opening: bool,
    pub optimize_buffs: bool,
    pub beam_width: usize,
    pub beam_width_explicit: bool,
    pub beam_seeds: usize,
    pub max_windows: usize,
    pub candidate_policies: Vec<String>,
    pub top: usize,
    pub jobs: Option<usize>,
    pub ai_coach: bool,
    pub ai_rounds: usize,
    pub ai_text: Option<String>,
    pub ai_guide: bool,
}

pub fn parse_freerun_args(raw: &[String]) -> Result<FreerunArgs, String> {
    let mut out = FreerunArgs {
        config: None,
        dump_config: None,
        av: None,
        max_turns: 400,
        crit: CritMode::Expected,
        auto_ult: true,
        policy_overrides: Vec::new(),
        timeline: false,
        json_out: None,
        auto: false,
        budget_secs: None,
        optimize_opening: false,
        optimize_buffs: false,
        beam_width: 6,
        beam_width_explicit: false,
        beam_seeds: 2,
        max_windows: 28,
        candidate_policies: vec![
            "E".to_string(),
            "EA".to_string(),
            "EAA".to_string(),
            "A".to_string(),
        ],
        top: 10,
        jobs: None,
        ai_coach: false,
        ai_rounds: 2,
        ai_text: None,
        ai_guide: false,
    };

    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--config" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --config")?;
                out.config = Some(PathBuf::from(v));
            }
            "--dump-config" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --dump-config")?;
                out.dump_config = Some(PathBuf::from(v));
            }
            "--av" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av")?;
                out.av = Some(v.parse().map_err(|_| format!("invalid --av: {v}"))?);
            }
            "--max-turns" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --max-turns")?;
                out.max_turns = v.parse().map_err(|_| format!("invalid --max-turns: {v}"))?;
            }
            "--crit" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --crit")?;
                out.crit = parse_crit_mode(v)?;
            }
            "--no-auto-ult" => out.auto_ult = false,
            "--timeline" => out.timeline = true,
            "--json" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --json")?;
                out.json_out = Some(PathBuf::from(v));
            }
            "--auto" | "--search" | "--beam" => out.auto = true,
            "--budget" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --budget")?;
                let trimmed = v.trim().trim_end_matches(['s', 'S']);
                let secs: f64 = trimmed
                    .parse()
                    .map_err(|_| format!("invalid --budget: {v}"))?;
                if !secs.is_finite() || secs <= 0.0 {
                    return Err(format!("--budget must be > 0: {v}"));
                }
                out.budget_secs = Some(secs);
            }
            "--optimize-opening" => out.optimize_opening = true,
            "--optimize-buffs" => out.optimize_buffs = true,
            "--beam-width" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --beam-width")?;
                out.beam_width = v
                    .parse()
                    .map_err(|_| format!("invalid --beam-width: {v}"))?;
                out.beam_width_explicit = true;
            }
            "--beam-seeds" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --beam-seeds")?;
                out.beam_seeds = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --beam-seeds: {v}"))?
                    .clamp(1, 8);
            }
            "--max-windows" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --max-windows")?;
                out.max_windows = v
                    .parse()
                    .map_err(|_| format!("invalid --max-windows: {v}"))?;
            }
            "--policies" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --policies")?;
                let mut parsed = Vec::new();
                for tok in v.split(',') {
                    if !tok.trim().is_empty() {
                        parsed.push(normalize_policy(tok)?);
                    }
                }
                if parsed.is_empty() {
                    return Err("--policies must contain at least one policy".to_string());
                }
                out.candidate_policies = parsed;
            }
            "--policy" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --policy")?;
                for pair in v.split(',') {
                    let pair = pair.trim();
                    if pair.is_empty() {
                        continue;
                    }
                    let (name, pol) = pair.split_once('=').ok_or_else(|| {
                        format!("invalid --policy entry '{pair}': expected Name=Policy")
                    })?;
                    out.policy_overrides
                        .push((name.trim().to_string(), normalize_policy(pol)?));
                }
            }
            "--top" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --top")?;
                out.top = v.parse().map_err(|_| format!("invalid --top: {v}"))?;
            }
            "--ai-coach" => out.ai_coach = true,
            "--ai-rounds" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --ai-rounds")?;
                out.ai_rounds = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --ai-rounds: {v}"))?
                    .clamp(1, 4);
                out.ai_coach = true;
            }
            "--ai-text" => {
                i += 1;
                out.ai_text = Some(raw.get(i).ok_or("missing value for --ai-text")?.clone());
            }
            "--ai-guide" => out.ai_guide = true,
            "--jobs" | "-j" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --jobs")?;
                out.jobs = Some(v.parse().map_err(|_| format!("invalid --jobs: {v}"))?);
            }
            "-h" | "--help" => return Err(String::new()),
            arg if !arg.starts_with('-') && out.config.is_none() => {
                out.config = Some(PathBuf::from(arg));
            }
            other => return Err(format!("unknown freerun argument: {other}")),
        }
        i += 1;
    }
    Ok(out)
}

fn load_spec_for_freerun(
    _repo_root: &Path,
    _loader: &mut GameDataLoader,
    args: &FreerunArgs,
) -> Result<(BattleSetupSpec, String, Option<f64>), String> {
    let cfg_path = args
        .config
        .as_ref()
        .ok_or("hsr freerun requires --config <path.json> (see examples/*.json)")?;
    let raw = std::fs::read_to_string(cfg_path)
        .map_err(|e| format!("failed to read config {}: {e}", cfg_path.display()))?;
    let mut spec: BattleSetupSpec = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse BattleSetupSpec JSON {}: {e}", cfg_path.display()))?;
    spec.auto_ult = args.auto_ult;
    spec.crit_mode = Some(args.crit);
    spec.defer_opening_drain = false;
    let label = cfg_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json")
        .to_string();
    Ok((spec, label, None))
}

fn metrics_to_json(m: &RolloutMetrics) -> Value {
    let pol_map: BTreeMap<&str, &str> = m
        .policies
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    json!({
        "policies": pol_map,
        "victory": m.victory,
        "defeat": m.defeat,
        "final_av": m.final_av,
        "final_cycle": m.final_cycle,
        "final_wave": m.final_wave,
        "total_turns": m.total_turns,
        "total_actions": m.total_actions,
        "ult_count": m.ult_count,
        "player_damage": m.player_damage,
        "player_hits": m.player_hits,
        "total_damage": m.total_damage,
        "dpav100": m.dpav100,
        "by_actor_damage": m.by_actor_damage,
        "elapsed_ms": m.elapsed_ms,
    })
}

fn build_probe_policies(
    team_names: &[String],
    base_spec: &BattleSetupSpec,
    pinned: &BTreeMap<String, String>,
) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<Vec<(String, String)>> = Vec::new();
    let log_pol: Vec<(String, String)> = base_spec
        .team
        .iter()
        .map(|m| (m.name.clone(), m.policy.clone()))
        .collect();
    out.push(log_pol);
    for uniform in ["E", "EA", "EAA"] {
        let pol: Vec<(String, String)> = team_names
            .iter()
            .map(|n| {
                let p = pinned
                    .get(n)
                    .cloned()
                    .unwrap_or_else(|| uniform.to_string());
                (n.clone(), p)
            })
            .collect();
        if !out.contains(&pol) {
            out.push(pol);
        }
    }
    out
}

fn score_spec_variant(
    loader: &mut GameDataLoader,
    spec: &BattleSetupSpec,
    probe_policies: &[Vec<(String, String)>],
    max_av: f64,
    max_turns: usize,
    n_jobs: usize,
) -> Result<(RolloutMetrics, TurnSimulator), String> {
    let mut sim = build_battle(loader, spec)?;
    if !sim.battle_started {
        sim.start_battle(false)?;
    }
    let jobs = n_jobs.min(probe_policies.len().max(1)).max(1);
    let results: Mutex<Vec<RolloutMetrics>> = Mutex::new(Vec::with_capacity(probe_policies.len()));
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let next_idx = Mutex::new(0usize);

    std::thread::scope(|s| {
        for _ in 0..jobs {
            let next_idx = &next_idx;
            let results = &results;
            let first_err = &first_err;
            let worker_base = sim.clone();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let idx = {
                        let mut g = next_idx.lock().unwrap();
                        if *g >= probe_policies.len() {
                            break;
                        }
                        let cur = *g;
                        *g += 1;
                        cur
                    };
                    match evaluate_cloned_rollout_score_only(
                        &worker_base,
                        probe_policies[idx].clone(),
                        max_av,
                        max_turns,
                    ) {
                        Ok(m) => results.lock().unwrap().push(m),
                        Err(e) => {
                            let mut eg = first_err.lock().unwrap();
                            if eg.is_none() {
                                *eg = Some(e);
                            }
                            break;
                        }
                    }
                })
                .expect("spawn opening probe worker");
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    let mut ranked = results.into_inner().unwrap();
    ranked.sort_by(|a, b| compare_rollouts_desc(a, b).then_with(|| a.policies.cmp(&b.policies)));
    let best = ranked
        .into_iter()
        .next()
        .ok_or_else(|| "no probe rollout produced".to_string())?;
    Ok((best, sim))
}

const OPENING_NEAR_TIE_AV: f64 = 1.5;
const OPENING_NEAR_TIE_DMG_RATIO: f64 = 0.02;

fn canonical_opening_key(spec: &BattleSetupSpec) -> (Vec<String>, Option<String>, Vec<i64>) {
    let mut tech = spec.technique_users.clone();
    tech.sort();
    tech.dedup();
    let mut buffs = spec.extra_maze_buff_ids.clone();
    buffs.sort();
    buffs.dedup();
    (tech, spec.team_leader.clone(), buffs)
}

fn compute_opening_diffs(base_spec: &BattleSetupSpec, cand_spec: &BattleSetupSpec) -> Vec<String> {
    let mut diffs = Vec::new();
    let base_tech: FxHashSet<&str> = base_spec
        .technique_users
        .iter()
        .map(String::as_str)
        .collect();
    let cand_tech: FxHashSet<&str> = cand_spec
        .technique_users
        .iter()
        .map(String::as_str)
        .collect();
    for t in &base_spec.technique_users {
        if !cand_tech.contains(t.as_str()) {
            diffs.push(format!("tech:-{t}"));
        }
    }
    for t in &cand_spec.technique_users {
        if !base_tech.contains(t.as_str()) {
            diffs.push(format!("tech:+{t}"));
        }
    }
    if cand_spec.team_leader != base_spec.team_leader {
        diffs.push(format!(
            "leader:{}->{}",
            base_spec.team_leader.as_deref().unwrap_or("none"),
            cand_spec.team_leader.as_deref().unwrap_or("none")
        ));
    }
    let base_buffs: FxHashSet<i64> = base_spec.extra_maze_buff_ids.iter().copied().collect();
    let cand_buffs: FxHashSet<i64> = cand_spec.extra_maze_buff_ids.iter().copied().collect();
    if base_buffs != cand_buffs {
        let old_b: Vec<String> = base_spec
            .extra_maze_buff_ids
            .iter()
            .filter(|id| !cand_buffs.contains(id))
            .map(|id| id.to_string())
            .collect();
        let new_b: Vec<String> = cand_spec
            .extra_maze_buff_ids
            .iter()
            .filter(|id| !base_buffs.contains(id))
            .map(|id| id.to_string())
            .collect();
        diffs.push(format!("buff:{}->{}", old_b.join(","), new_b.join(",")));
    }
    diffs
}

fn is_near_tied_opening(cand: &RolloutMetrics, best: &RolloutMetrics) -> bool {
    if cand.victory != best.victory || cand.defeat != best.defeat {
        return false;
    }
    if cand.victory {
        if (cand.final_av - best.final_av).abs() <= OPENING_NEAR_TIE_AV {
            return true;
        }
        let denom = best.player_damage.abs().max(1.0);
        let dmg_gap = (best.player_damage - cand.player_damage) / denom;
        dmg_gap <= OPENING_NEAR_TIE_DMG_RATIO
    } else if !cand.defeat {
        cand.final_wave == best.final_wave
            && (cand.remaining_enemy_hp_ratio - best.remaining_enemy_hp_ratio).abs() <= 0.02
    } else {
        let denom = best.player_damage.abs().max(1.0);
        ((best.player_damage - cand.player_damage) / denom).abs() <= OPENING_NEAR_TIE_DMG_RATIO
    }
}

/// Retains up to `max_keep` distinct opening/buff candidate indices (with index `0` as baseline):
/// always keeps baseline (`0`), the best alternate, and any near-tied opening within `1.5 AV`
/// or `2%` damage of the overall best static rollout.
fn select_opening_shortlist(candidates: &[RolloutMetrics], max_keep: usize) -> Vec<usize> {
    if candidates.is_empty() || max_keep == 0 {
        return Vec::new();
    }
    let mut selected: Vec<usize> = vec![0];
    if candidates.len() == 1 || max_keep == 1 {
        return selected;
    }
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| compare_rollouts_desc(&candidates[a], &candidates[b]).then_with(|| a.cmp(&b)));
    let best_idx = order[0];
    // Always retain the best alternate candidate (distinct from baseline).
    if let Some(&best_alt) = order.iter().find(|&&i| i != 0) {
        selected.push(best_alt);
    }
    // Fill remaining slots with near-tied candidates (within 1.5 AV or 2% dmg of overall best).
    let best_m = &candidates[best_idx];
    for &idx in &order {
        if selected.len() >= max_keep {
            break;
        }
        if selected.contains(&idx) {
            continue;
        }
        if is_near_tied_opening(&candidates[idx], best_m) {
            selected.push(idx);
        }
    }
    selected
}

struct OpeningCandidate {
    spec: BattleSetupSpec,
    sim: TurnSimulator,
    metrics: RolloutMetrics,
    diffs: Vec<String>,
}

/// Fast lightweight verification of a shortlisted opening/buff candidate:
/// compact heuristic top-32 policy grid + 1-pass `refine_ult_delays` + `refine_two_move_lookahead`
/// (skipping full Beam).
#[allow(clippy::too_many_arguments)]
fn fast_verify_opening_candidate(
    base_sim: &TurnSimulator,
    team_names: &[String],
    candidate_policies: &[String],
    pinned: &BTreeMap<String, String>,
    solver_priors: &crate::beam::SolverPriors,
    max_av: f64,
    max_turns: usize,
    n_jobs: usize,
) -> Result<RolloutMetrics, String> {
    let mut sim = base_sim.clone();
    if !sim.battle_started {
        sim.start_battle(false)?;
    }
    let profile = std::sync::Arc::new(crate::solver::detect_profiles_with_priors(
        &sim,
        Some(solver_priors),
    ));
    let _ = crate::beam::seed_default_ally_targets(&mut sim, &profile);
    let has_infinite_enemy = profile.signals.has_infinite_enemy;

    let mut grid = generate_policy_grid(team_names, candidate_policies, pinned);
    reorder_grid_heuristic_first(&mut grid, &profile);
    grid.truncate(32);
    if grid.is_empty() {
        return Err("empty policy grid for opening verification".to_string());
    }

    let jobs = n_jobs.min(grid.len()).max(1);
    let next_idx = Mutex::new(0usize);
    let results: Mutex<Vec<RolloutMetrics>> = Mutex::new(Vec::with_capacity(grid.len()));
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let best_clear_av_bits = std::sync::atomic::AtomicU64::new(max_av.to_bits());

    std::thread::scope(|s| {
        for _ in 0..jobs {
            let next_idx = &next_idx;
            let results = &results;
            let first_err = &first_err;
            let grid = &grid;
            let best_clear_av_bits = &best_clear_av_bits;
            let wb = sim.clone();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let idx = {
                        let mut g = next_idx.lock().unwrap();
                        if *g >= grid.len() {
                            break;
                        }
                        let cur = *g;
                        *g += 1;
                        cur
                    };
                    let dyn_max_av = if has_infinite_enemy {
                        max_av
                    } else {
                        f64::from_bits(
                            best_clear_av_bits.load(std::sync::atomic::Ordering::Relaxed),
                        )
                        .min(max_av)
                    };
                    match evaluate_cloned_rollout_score_only(&wb, grid[idx].clone(), dyn_max_av, max_turns) {
                        Ok(m) => {
                            if m.victory && !has_infinite_enemy {
                                let nc = (m.final_av + 0.05).min(max_av);
                                let mut cur = best_clear_av_bits
                                    .load(std::sync::atomic::Ordering::Relaxed);
                                while nc < f64::from_bits(cur) {
                                    match best_clear_av_bits.compare_exchange_weak(
                                        cur,
                                        nc.to_bits(),
                                        std::sync::atomic::Ordering::Relaxed,
                                        std::sync::atomic::Ordering::Relaxed,
                                    ) {
                                        Ok(_) => break,
                                        Err(prev) => cur = prev,
                                    }
                                }
                            }
                            results.lock().unwrap().push(m);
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
                .expect("spawn opening verify worker");
        }
    });
    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    let mut ranked = results.into_inner().unwrap();
    ranked.sort_by(|a, b| compare_rollouts_desc(a, b).then_with(|| a.policies.cmp(&b.policies)));
    let top_pols = ranked[0].policies.clone();

    let t_s = Instant::now();
    let mut best_sim = sim.clone();
    for (name, pol) in &top_pols {
        if let Some(e) = best_sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    best_sim.auto_ult = true;
    best_sim.world.auto_ult = true;
    let mut best_sum = best_sim.run_until_av(max_av, max_turns)?;
    let mut best_m = collect_metrics(
        &best_sim,
        &best_sum,
        top_pols.clone(),
        t_s.elapsed().as_secs_f64() * 1000.0,
    );

    let cfg = crate::beam::BeamConfig {
        beam_width: 4,
        max_windows: 16,
        av_budget: max_av,
        max_turns,
        workers: n_jobs,
        priors: solver_priors.clone(),
        profile,
    };

    let mut decisions: Vec<crate::beam::UltDecision> = Vec::new();
    if let Ok(ures) = crate::beam::refine_ult_delays(
        &sim,
        &top_pols,
        &decisions,
        &[],
        (best_m.clone(), best_sum.clone(), best_sim.clone()),
        &cfg,
        None,
    ) {
        if !ures.added_holds.is_empty() {
            decisions.extend(ures.added_holds);
            best_m = ures.best_metrics;
            best_sum = ures.best_summary;
            best_sim = ures.best_sim;
        }
    }
    if let Ok(lres) = crate::beam::refine_two_move_lookahead(
        &sim,
        &top_pols,
        &decisions,
        &[],
        (best_m.clone(), best_sum, best_sim),
        &cfg,
        None,
    ) {
        if !lres.flips.is_empty() {
            best_m = lres.best_metrics;
        }
    }
    Ok(best_m)
}

#[allow(clippy::too_many_arguments)]
fn optimize_opening_and_buffs(
    loader: &mut GameDataLoader,
    base_spec: &BattleSetupSpec,
    base_sim: &TurnSimulator,
    team_names: &[String],
    candidate_policies: &[String],
    pinned: &BTreeMap<String, String>,
    solver_priors: &crate::beam::SolverPriors,
    max_av: f64,
    max_turns: usize,
    n_jobs: usize,
    optimize_opening: bool,
    optimize_buffs: bool,
) -> Result<(BattleSetupSpec, TurnSimulator, Vec<String>, usize, f64), String> {
    let t0 = Instant::now();
    let probes = build_probe_policies(team_names, base_spec, pinned);
    let base_metrics = {
        let mut ranked = Vec::with_capacity(probes.len());
        for p in &probes {
            let m = evaluate_cloned_rollout_score_only(base_sim, p.clone(), max_av, max_turns)?;
            ranked.push(m);
        }
        ranked.sort_by(compare_rollouts_desc);
        ranked.into_iter().next().unwrap()
    };
    let mut best_static_idx = 0usize;
    let mut seen_keys: FxHashSet<(Vec<String>, Option<String>, Vec<i64>)> = FxHashSet::default();
    seen_keys.insert(canonical_opening_key(base_spec));
    let mut candidates: Vec<OpeningCandidate> = vec![OpeningCandidate {
        spec: base_spec.clone(),
        sim: base_sim.clone(),
        metrics: base_metrics,
        diffs: Vec::new(),
    }];
    let mut evals = 1usize;

    // 1) Selectable stage buffs (PF / AS / Peak 3-choice buffs).
    if optimize_buffs {
        let selectable =
            hsr_data::stage::resolve_selectable_stage_buffs(&mut loader.tables, base_spec.stage_id);
        if selectable.len() >= 2 {
            let sel_set: FxHashSet<i64> = selectable.iter().copied().collect();
            let base_other_buffs: Vec<i64> = base_spec
                .extra_maze_buff_ids
                .iter()
                .copied()
                .filter(|id| !sel_set.contains(id))
                .collect();
            for bid in selectable {
                let mut cand_buffs = base_other_buffs.clone();
                cand_buffs.push(bid);
                let mut cand_spec = base_spec.clone();
                cand_spec.extra_maze_buff_ids = cand_buffs;
                let key = canonical_opening_key(&cand_spec);
                if !seen_keys.insert(key) {
                    continue;
                }
                evals += 1;
                if let Ok((m, sim)) =
                    score_spec_variant(loader, &cand_spec, &probes, max_av, max_turns, n_jobs)
                {
                    if compare_rollouts_desc(&m, &candidates[best_static_idx].metrics)
                        == Ordering::Less
                    {
                        best_static_idx = candidates.len();
                    }
                    let diffs = compute_opening_diffs(base_spec, &cand_spec);
                    candidates.push(OpeningCandidate {
                        spec: cand_spec,
                        sim,
                        metrics: m,
                        diffs,
                    });
                }
            }
        }
    }

    // 2) Opening technique toggles + team_leader (entry character).
    if optimize_opening {
        let n_team = team_names.len().min(4);
        let non_team_tech: Vec<String> = base_spec
            .technique_users
            .iter()
            .filter(|t| !team_names.iter().any(|m| m == *t))
            .cloned()
            .collect();
        let masks = 1usize << n_team;
        let anchor_spec = candidates[best_static_idx].spec.clone();
        for mask in 0..masks {
            let mut tech = Vec::with_capacity(n_team + non_team_tech.len());
            for (idx, name) in team_names.iter().take(n_team).enumerate() {
                if (mask & (1 << idx)) != 0 {
                    tech.push(name.clone());
                }
            }
            tech.extend(non_team_tech.iter().cloned());
            let mut cand_spec = anchor_spec.clone();
            cand_spec.technique_users = tech;
            let key = canonical_opening_key(&cand_spec);
            if !seen_keys.insert(key) {
                continue;
            }
            evals += 1;
            if let Ok((m, sim)) =
                score_spec_variant(loader, &cand_spec, &probes, max_av, max_turns, n_jobs)
            {
                if compare_rollouts_desc(&m, &candidates[best_static_idx].metrics)
                    == Ordering::Less
                {
                    best_static_idx = candidates.len();
                }
                let diffs = compute_opening_diffs(base_spec, &cand_spec);
                candidates.push(OpeningCandidate {
                    spec: cand_spec,
                    sim,
                    metrics: m,
                    diffs,
                });
            }
        }

        let tech_anchor_spec = candidates[best_static_idx].spec.clone();
        for leader in team_names {
            if tech_anchor_spec.team_leader.as_deref() == Some(leader.as_str()) {
                continue;
            }
            let mut cand_spec = tech_anchor_spec.clone();
            cand_spec.team_leader = Some(leader.clone());
            cand_spec.entry_element = None;
            cand_spec.entry_toughness = None;
            let key = canonical_opening_key(&cand_spec);
            if !seen_keys.insert(key) {
                continue;
            }
            evals += 1;
            if let Ok((m, sim)) =
                score_spec_variant(loader, &cand_spec, &probes, max_av, max_turns, n_jobs)
            {
                if compare_rollouts_desc(&m, &candidates[best_static_idx].metrics)
                    == Ordering::Less
                {
                    best_static_idx = candidates.len();
                }
                let diffs = compute_opening_diffs(base_spec, &cand_spec);
                candidates.push(OpeningCandidate {
                    spec: cand_spec,
                    sim,
                    metrics: m,
                    diffs,
                });
            }
        }
    }

    // Retain up to top-3 distinct candidates (baseline + best alternate + near-tie within 1.5 AV / 2% dmg)
    // and verify each with a fast lightweight search (top-32 heuristic grid + 1-pass UltDelay + 2-Move).
    let static_metrics: Vec<RolloutMetrics> = candidates.iter().map(|c| c.metrics.clone()).collect();
    let shortlist = select_opening_shortlist(&static_metrics, 3);
    let mut chosen_idx = shortlist[0];
    if shortlist.len() >= 2 {
        let mut best_verified: Option<(usize, RolloutMetrics)> = None;
        let mut verify_notes: Vec<String> = Vec::with_capacity(shortlist.len());
        for &idx in &shortlist {
            let cand = &candidates[idx];
            let label = if cand.diffs.is_empty() {
                "baseline".to_string()
            } else {
                cand.diffs.join("+")
            };
            let verified_m = match fast_verify_opening_candidate(
                &cand.sim,
                team_names,
                candidate_policies,
                pinned,
                solver_priors,
                max_av,
                max_turns,
                n_jobs,
            ) {
                Ok(m) => m,
                Err(_) => cand.metrics.clone(),
            };
            verify_notes.push(format!(
                "{label}:{:.2}->{:.2}({:.1}M,{})",
                cand.metrics.final_av,
                verified_m.final_av,
                verified_m.player_damage / 1e6,
                if verified_m.victory {
                    "W"
                } else if verified_m.defeat {
                    "L"
                } else {
                    "T"
                }
            ));
            let beats = best_verified.as_ref().is_none_or(|(_, cur)| {
                compare_rollouts_desc(&verified_m, cur) == Ordering::Less
            });
            if beats {
                best_verified = Some((idx, verified_m));
            }
        }
        if let Some((win_idx, _)) = best_verified {
            chosen_idx = win_idx;
        }
        println!(
            "  Opening/Buff Shortlist Verify (top={}/{}): [{}]",
            shortlist.len(),
            candidates.len(),
            verify_notes.join(" | ")
        );
    }

    let winner = candidates.swap_remove(chosen_idx);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok((winner.spec, winner.sim, winner.diffs, evals, elapsed_ms))
}

fn reorder_grid_heuristic_first(
    grid: &mut Vec<Vec<(String, String)>>,
    profile: &crate::solver::CompositeProfile,
) {
    grid.sort_by_key(|combo| {
        let bias = profile.seed_bias(combo);
        let non_e = combo.iter().filter(|(_, p)| p != "E").count();
        let all_same = combo.iter().all(|(_, p)| p == &combo[0].1);
        let base_bucket = if all_same {
            0usize
        } else if non_e <= 1 {
            1usize
        } else {
            2usize + non_e
        };
        (-bias, base_bucket)
    });
}

fn format_hold_decision_short(d: &crate::beam::UltDecision) -> String {
    match d.hold_rule.as_ref().and_then(crate::beam::HoldRule::format_short) {
        Some(tag) => format!("{}@av={:.1}(w{},{tag})", d.actor, d.av, d.wave),
        None => format!("{}@av={:.1}(w{})", d.actor, d.av, d.wave),
    }
}

struct PostBeamRefined {
    metrics: RolloutMetrics,
    summary: hsr_kernel::simulator::BattleSummary,
    sim: TurnSimulator,
    decisions: Vec<crate::beam::UltDecision>,
    flips: Vec<crate::beam::ActionFlip>,
}

/// Runs the post-Beam local refinement chain (`Per-Action E<->A`, `2-Move Lookahead`,
/// `Ult Delay`, and optional ILS `E<->A` follow-up) on a single Beam candidate path.
#[allow(clippy::too_many_arguments)]
fn run_post_beam_refine_chain(
    targeted_base: &TurnSimulator,
    policies: &[(String, String)],
    cand: crate::beam::BeamCandidate,
    seed_cfg: &crate::beam::BeamConfig,
    deadline: Option<Instant>,
    ea_rounds: usize,
    label_prefix: &str,
) -> PostBeamRefined {
    let mut final_m = cand.metrics;
    let mut final_sum = cand.summary;
    let mut final_sim = cand.sim;
    let mut seed_decisions = cand.decisions;
    let mut combined_flips = cand.turn_flips;
    let beam_decisions_snapshot = seed_decisions.clone();

    match crate::beam::refine_per_action_ea_with_flips(
        targeted_base,
        policies,
        &beam_decisions_snapshot,
        &combined_flips,
        (final_m.clone(), final_sum.clone(), final_sim.clone()),
        seed_cfg,
        ea_rounds,
    ) {
        Ok(rres) => {
            let rb = &rres.best_metrics;
            let flips: Vec<String> = rres
                .flips
                .iter()
                .map(|f| {
                    format!(
                        "{}#{}({}->{},av={:.1})",
                        f.actor,
                        f.turn_idx + 1,
                        f.from,
                        f.to,
                        f.av
                    )
                })
                .collect();
            println!(
                "  {label_prefix}Per-Action E<->A Refine (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | flips=[{}]",
                rres.evaluations,
                rres.elapsed_ms,
                rb.player_damage,
                rb.player_damage - final_m.player_damage,
                rb.final_av,
                rb.final_av - final_m.final_av,
                rb.victory,
                flips.join(", ")
            );
            if !rres.flips.is_empty() {
                combined_flips.extend(rres.flips);
            }
            final_m = rres.best_metrics;
            final_sum = rres.best_summary;
            final_sim = rres.best_sim;
        }
        Err(e) => eprintln!("  {label_prefix}Per-Action E<->A Refine failed: {e}"),
    }

    match crate::beam::refine_two_move_lookahead(
        targeted_base,
        policies,
        &beam_decisions_snapshot,
        &combined_flips,
        (final_m.clone(), final_sum.clone(), final_sim.clone()),
        seed_cfg,
        deadline,
    ) {
        Ok(lres) => {
            if !lres.flips.is_empty() {
                let lb = &lres.best_metrics;
                let flips: Vec<String> = lres
                    .flips
                    .iter()
                    .map(|f| {
                        format!(
                            "{}#{}({}->{},av={:.1})",
                            f.actor,
                            f.turn_idx + 1,
                            f.from,
                            f.to,
                            f.av
                        )
                    })
                    .collect();
                println!(
                    "  {label_prefix}2-Move Lookahead Refine (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | flips=[{}]",
                    lres.evaluations,
                    lres.elapsed_ms,
                    lb.player_damage,
                    lb.player_damage - final_m.player_damage,
                    lb.final_av,
                    lb.final_av - final_m.final_av,
                    lb.victory,
                    flips.join(", ")
                );
                combined_flips.extend(lres.flips);
                final_m = lres.best_metrics;
                final_sum = lres.best_summary;
                final_sim = lres.best_sim;
            }
        }
        Err(e) => eprintln!("  {label_prefix}2-Move Lookahead Refine failed: {e}"),
    }

    let mut ures_added = false;
    match crate::beam::refine_ult_delays(
        targeted_base,
        policies,
        &seed_decisions,
        &combined_flips,
        (final_m.clone(), final_sum.clone(), final_sim.clone()),
        seed_cfg,
        deadline,
    ) {
        Ok(ures) => {
            if !ures.added_holds.is_empty() {
                ures_added = true;
                let ub = &ures.best_metrics;
                let uholds: Vec<String> = ures
                    .added_holds
                    .iter()
                    .map(format_hold_decision_short)
                    .collect();
                println!(
                    "  {label_prefix}Post-Beam Ult Delay Refine (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | holds=[{}]",
                    ures.evaluations,
                    ures.elapsed_ms,
                    ub.player_damage,
                    ub.player_damage - final_m.player_damage,
                    ub.final_av,
                    ub.final_av - final_m.final_av,
                    ub.victory,
                    uholds.join(", ")
                );
                seed_decisions.extend(ures.added_holds);
                final_m = ures.best_metrics;
                final_sum = ures.best_summary;
                final_sim = ures.best_sim;
            }
        }
        Err(e) => eprintln!("  {label_prefix}Post-Beam Ult Delay Refine failed: {e}"),
    }

    // ILS follow-up: newly discovered Ult holds can shift SP/energy timing enough
    // to unlock better per-turn E<->A flips.
    if ures_added && deadline.is_none_or(|d| Instant::now() < d) {
        if let Ok(r2) = crate::beam::refine_per_action_ea_with_flips(
            targeted_base,
            policies,
            &seed_decisions,
            &combined_flips,
            (final_m.clone(), final_sum.clone(), final_sim.clone()),
            seed_cfg,
            1,
        ) {
            if !r2.flips.is_empty() {
                let rb = &r2.best_metrics;
                let flips: Vec<String> = r2
                    .flips
                    .iter()
                    .map(|f| {
                        format!(
                            "{}#{}({}->{},av={:.1})",
                            f.actor,
                            f.turn_idx + 1,
                            f.from,
                            f.to,
                            f.av
                        )
                    })
                    .collect();
                println!(
                    "  {label_prefix}ILS E<->A Re-Polish (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | flips=[{}]",
                    r2.evaluations,
                    r2.elapsed_ms,
                    rb.player_damage,
                    rb.player_damage - final_m.player_damage,
                    rb.final_av,
                    rb.final_av - final_m.final_av,
                    rb.victory,
                    flips.join(", ")
                );
                combined_flips.extend(r2.flips);
                final_m = r2.best_metrics;
                final_sum = r2.best_summary;
                final_sim = r2.best_sim;
            }
        }
        if deadline.is_none_or(|d| Instant::now() < d) {
            if let Ok(l2) = crate::beam::refine_two_move_lookahead(
                targeted_base,
                policies,
                &seed_decisions,
                &combined_flips,
                (final_m.clone(), final_sum.clone(), final_sim.clone()),
                seed_cfg,
                deadline,
            ) {
                if !l2.flips.is_empty() {
                    let lb = &l2.best_metrics;
                    let flips: Vec<String> = l2
                        .flips
                        .iter()
                        .map(|f| {
                            format!(
                                "{}#{}({}->{},av={:.1})",
                                f.actor,
                                f.turn_idx + 1,
                                f.from,
                                f.to,
                                f.av
                            )
                        })
                        .collect();
                    println!(
                        "  {label_prefix}ILS 2-Move Re-Polish (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | flips=[{}]",
                        l2.evaluations,
                        l2.elapsed_ms,
                        lb.player_damage,
                        lb.player_damage - final_m.player_damage,
                        lb.final_av,
                        lb.final_av - final_m.final_av,
                        lb.victory,
                        flips.join(", ")
                    );
                    combined_flips.extend(l2.flips);
                    final_m = l2.best_metrics;
                    final_sum = l2.best_summary;
                    final_sim = l2.best_sim;
                }
            }
        }
    }

    PostBeamRefined {
        metrics: final_m,
        summary: final_sum,
        sim: final_sim,
        decisions: seed_decisions,
        flips: combined_flips,
    }
}

fn summarize_human_strategy(
    sim: &TurnSimulator,
    policies: &[(String, String)],
    decisions: &[crate::beam::UltDecision],
    flips: &[crate::beam::ActionFlip],
    opening_diffs: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    if !opening_diffs.is_empty() {
        let formatted: Vec<String> = opening_diffs
            .iter()
            .map(|d| {
                if let Some(name) = d.strip_prefix("tech:-") {
                    format!("{name} 不开秘技")
                } else if let Some(name) = d.strip_prefix("tech:+") {
                    format!("{name} 开启秘技")
                } else if let Some(rest) = d.strip_prefix("leader:") {
                    let (_, new_l) = rest.split_once("->").unwrap_or(("", rest));
                    format!("开怪角色改为 {new_l}")
                } else if let Some(rest) = d.strip_prefix("buff:") {
                    let (_, new_b) = rest.split_once("->").unwrap_or(("", rest));
                    format!("关卡增益改为 {new_b}")
                } else {
                    d.clone()
                }
            })
            .collect();
        lines.push(format!("开局调整：{}", formatted.join("；")));
    }

    for (actor, _) in policies {
        let mut ea_seq: Vec<&'static str> = Vec::new();
        for ev in &sim.turn_log {
            if ev.actor_name != *actor {
                continue;
            }
            match ev.action_kind.as_str() {
                "Basic" => ea_seq.push("A"),
                "Skill" => {
                    if !ev.ability_name.contains("Skill21") && !ev.ability_name.contains("Skill11") {
                        ea_seq.push("E");
                    }
                }
                _ => {}
            }
        }
        let loop_desc = if ea_seq.is_empty() {
            "无常规战技/普攻记录".to_string()
        } else if ea_seq.iter().all(|&x| x == "E") {
            "全程战技 (E)".to_string()
        } else if ea_seq.iter().all(|&x| x == "A") {
            "全程普攻 (A)".to_string()
        } else if ea_seq.len() >= 4
            && ea_seq.chunks(2).all(|c| c == ["E", "A"] || c == ["E"])
        {
            "EA 循环".to_string()
        } else if ea_seq.len() >= 4
            && ea_seq
                .chunks(3)
                .all(|c| matches!(c, ["E", "A", "A"] | ["E", "A"] | ["E"]))
        {
            "EAA 循环".to_string()
        } else {
            format!("实操序列 {}", ea_seq.join("→"))
        };

        let actor_flips: Vec<String> = flips
            .iter()
            .filter(|f| f.actor == *actor)
            .map(|f| format!("第{}动(@{:.1}AV) {}→{}", f.turn_idx + 1, f.av, f.from, f.to))
            .collect();
        let mut extra_notes = Vec::new();
        if !actor_flips.is_empty() {
            extra_notes.push(format!("关键变招：{}", actor_flips.join("，")));
        }
        if let Some(ent) = sim.world.get_entity(actor) {
            if let Some(ref ally_tgt) = ent.default_ally_target {
                extra_notes.push(format!("友方目标→{ally_tgt}"));
            }
            if let Some(ref aim) = ent.enemy_target_policy {
                if aim != "boss" {
                    extra_notes.push(format!("敌方集火→{aim}"));
                }
            }
        }
        if extra_notes.is_empty() {
            lines.push(format!("{actor}：{loop_desc}"));
        } else {
            lines.push(format!("{actor}：{loop_desc}（{}）", extra_notes.join("；")));
        }
    }

    // Summarize Ult holds (coalescing consecutive 1-turn holds by same actor in same wave).
    let mut i = 0usize;
    while i < decisions.len() {
        let d = &decisions[i];
        if d.choice == crate::beam::UltChoice::Hold {
            if let Some(desc) = d
                .hold_rule
                .as_ref()
                .and_then(crate::beam::HoldRule::format_human)
            {
                lines.push(format!("{} @ {:.1} AV (W{})：{desc}", d.actor, d.av, d.wave));
            } else {
                let start_av = d.av;
                let mut end_av = d.av;
                let mut cnt = 1usize;
                while i + 1 < decisions.len()
                    && decisions[i + 1].choice == crate::beam::UltChoice::Hold
                    && decisions[i + 1].actor == d.actor
                    && decisions[i + 1].wave == d.wave
                    && matches!(
                        decisions[i + 1].hold_rule,
                        None | Some(crate::beam::HoldRule::NextTurn)
                    )
                {
                    i += 1;
                    end_av = decisions[i].av;
                    cnt += 1;
                }
                if cnt == 1 {
                    lines.push(format!(
                        "{} @ {:.1} AV (W{})：暂缓开大 1 动",
                        d.actor, start_av, d.wave
                    ));
                } else {
                    lines.push(format!(
                        "{} @ {:.1}–{:.1} AV (W{})：连续留大 {} 动",
                        d.actor, start_av, end_av, d.wave, cnt
                    ));
                }
            }
        } else if let Some(ref tgt) = d.target {
            lines.push(format!(
                "{} @ {:.1} AV (W{})：大招指定 → {}",
                d.actor, d.av, d.wave, tgt
            ));
        }
        i += 1;
    }

    lines
}

pub fn run_freerun(repo_root: &Path, args: &FreerunArgs) -> i32 {
    let t_total = Instant::now();
    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let t_idx = Instant::now();
    let ability_index = match AbilityIndex::load_from_root(&data_root) {
        Ok(idx) => Arc::new(idx),
        Err(e) => {
            eprintln!("Failed to load AbilityIndex: {e}");
            return 2;
        }
    };
    let idx_ms = t_idx.elapsed().as_secs_f64() * 1000.0;

    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(&ability_index));
    let (mut spec, label, _log_final_av) = match load_spec_for_freerun(repo_root, &mut loader, args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Failed to load battle setup: {e}");
            return 1;
        }
    };

    let team_names: Vec<String> = spec.team.iter().map(|m| m.name.clone()).collect();
    let mut pinned: BTreeMap<String, String> = BTreeMap::new();
    for (raw_name, pol) in &args.policy_overrides {
        match resolve_member_name(&team_names, raw_name) {
            Ok(resolved) => {
                pinned.insert(resolved, pol.clone());
            }
            Err(e) => {
                eprintln!("Error: {e}");
                return 2;
            }
        }
    }
    for m in &mut spec.team {
        if let Some(pol) = pinned.get(&m.name) {
            m.policy = pol.clone();
        }
    }

    if let Some(ref dump_path) = args.dump_config {
        match serde_json::to_string_pretty(&spec) {
            Ok(text) => {
                if let Err(e) = std::fs::write(dump_path, text) {
                    eprintln!("Failed to write config {}: {e}", dump_path.display());
                    return 1;
                }
                println!("Wrote BattleSetupSpec config to {}", dump_path.display());
            }
            Err(e) => {
                eprintln!("Failed to serialize BattleSetupSpec: {e}");
                return 1;
            }
        }
    }

    let max_av = args.av.unwrap_or(150.0);
    let t_build = Instant::now();
    let mut base_sim = match build_battle(&mut loader, &spec) {
        Ok(sim) => sim,
        Err(e) => {
            eprintln!("Failed to build battle: {e}");
            return 1;
        }
    };
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

    let mut valid_targets_by_member: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for name in &team_names {
        let mut tgts = base_sim.valid_friend_select_targets(name, "Skill02");
        if tgts.is_empty() {
            tgts = base_sim.valid_friend_select_targets(name, "Skill03");
        }
        if tgts.is_empty() {
            tgts = base_sim.valid_servant_friend_select_targets(name);
        }
        valid_targets_by_member.insert(name.clone(), tgts);
    }

    if let Some(ref ai_text) = args.ai_text {
        match crate::llm::LlmConfig::load() {
            Ok(llm_cfg) => {
                let briefs: Vec<crate::llm::TeamMemberBrief> = spec
                    .team
                    .iter()
                    .map(|m| crate::llm::TeamMemberBrief {
                        name: m.name.clone(),
                        current_policy: m.policy.clone(),
                        actual_actions: String::new(),
                        skill_locked_after_ult: false,
                        valid_ally_targets: valid_targets_by_member
                            .get(&m.name)
                            .cloned()
                            .unwrap_or_default(),
                        current_ally_target: m.default_ally_target.clone(),
                        damage_pct: 0.0,
                        ult_casts: 0,
                        ended_hp: 1.0,
                    })
                    .collect();
                match crate::llm::parse_text_rotation(&llm_cfg, ai_text, &briefs) {
                    Ok(parsed) => {
                        println!("[AI Text Import] {}", parsed.summary);
                        for m in &mut spec.team {
                            if let Some(pol) = parsed.policies.get(&m.name) {
                                m.policy = pol.clone();
                                pinned.insert(m.name.clone(), pol.clone());
                            }
                            if let Some(tgt) = parsed.ally_targets.get(&m.name) {
                                m.default_ally_target = Some(tgt.clone());
                            }
                        }
                        for e in &mut base_sim.world.entities {
                            if let Some(pol) = parsed.policies.get(&e.name) {
                                e.policy = pol.clone();
                            }
                            if let Some(tgt) = parsed.ally_targets.get(&e.name) {
                                e.default_ally_target = Some(tgt.clone());
                            }
                            if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                                if let Some(ref aim) = parsed.enemy_target_policy {
                                    e.enemy_target_policy = Some(aim.clone());
                                }
                            }
                        }
                        let pol_s: Vec<String> = spec
                            .team
                            .iter()
                            .map(|m| format!("{}={}", m.name, m.policy))
                            .collect();
                        println!(
                            "  Parsed Policies: {} | ally_targets={:?} | aim={}",
                            pol_s.join(" "),
                            parsed.ally_targets,
                            parsed.enemy_target_policy.as_deref().unwrap_or("boss")
                        );
                    }
                    Err(e) => eprintln!("[AI Text Import] 失败: {e}"),
                }
            }
            Err(e) => eprintln!("[AI Text Import] {e}"),
        }
    }

    if !args.auto {
        let policies: Vec<(String, String)> = spec
            .team
            .iter()
            .map(|m| (m.name.clone(), m.policy.clone()))
            .collect();

        let (metrics, sim) =
            match evaluate_cloned_rollout(&base_sim, policies, max_av, args.max_turns) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("Freerun simulation failed: {e}");
                    return 1;
                }
            };

        let status = if metrics.victory {
            "VICTORY"
        } else if metrics.defeat {
            "DEFEAT"
        } else {
            "TIMEOUT"
        };
        let pol_str: Vec<String> = metrics
            .policies
            .iter()
            .map(|(n, p)| format!("{n}={p}"))
            .collect();
        println!(
            "FreeRun [{label}] stage={} status={status} av={:.2}/{:.2} cycle={} wave={} turns={} ults={}",
            spec.stage_id,
            metrics.final_av,
            max_av,
            metrics.final_cycle,
            metrics.final_wave,
            metrics.total_turns,
            metrics.ult_count
        );
        println!("  Policies : {}", pol_str.join(" | "));
        println!(
            "  Damage   : {:.0} ({} hits, {:.0} dmg/100AV)  [index={idx_ms:.1}ms, build={build_ms:.1}ms, sim={:.2}ms]",
            metrics.player_damage, metrics.player_hits, metrics.dpav100, metrics.elapsed_ms
        );
        if !metrics.by_actor_damage.is_empty() {
            let mut sorted: Vec<(&String, &f64)> = metrics.by_actor_damage.iter().collect();
            sorted.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(Ordering::Equal));
            let parts: Vec<String> = sorted
                .iter()
                .map(|(nm, dmg)| {
                    let pct = if metrics.player_damage > 0.0 {
                        **dmg / metrics.player_damage * 100.0
                    } else {
                        0.0
                    };
                    format!("{nm}: {:.0} ({pct:.1}%)", **dmg)
                })
                .collect();
            println!("  Breakdown: {}", parts.join(" | "));
        }
        if args.timeline {
            println!("  Timeline ({} events):", sim.turn_log.len());
            for ev in &sim.turn_log {
                println!(
                    "    av={:7.2} c{} w{} {:<12} {:<10} sp={} dmg={:10.0}  {}",
                    ev.av,
                    ev.cycle,
                    ev.wave,
                    ev.actor_name,
                    ev.action_kind,
                    ev.sp_after,
                    ev.damage_dealt,
                    ev.ability_name
                );
            }
            println!("  End State:");
            for e in &sim.world.entities {
                if e.is_countdown || e.is_stage_controller || e.is_battle_event {
                    continue;
                }
                if e.is_enemy {
                    if e.current_hp > 0.0 || e.is_infinite_hp {
                        println!(
                            "    [ENEMY ] {:<16} hp={:.0}/{:.0} inf={} lock={:.2} phase={}/{} tough={:.0}/{:.0}",
                            e.name,
                            e.current_hp,
                            e.base_max_hp,
                            e.is_infinite_hp,
                            e.hp_lock_ratio,
                            e.monster_phase,
                            e.max_phase,
                            e.current_toughness,
                            e.max_toughness
                        );
                    }
                } else {
                    let req = sim.ultimate_energy_required(&e.name);
                    let can_u = sim.can_cast_ultimate(&e.name);
                    println!(
                        "    [PLAYER] {:<16} hp={:.0}/{:.0} ep={:.1}/{:.1} req={:.1} can_ult={} usable03={}",
                        e.name,
                        e.current_hp,
                        e.base_max_hp,
                        e.energy,
                        e.max_energy,
                        req,
                        can_u,
                        sim.is_skill_usable_ref(&e.name, "Skill03")
                    );
                }
            }
        }
        if let Some(ref json_path) = args.json_out {
            let timeline_json: Vec<Value> = sim
                .turn_log
                .iter()
                .map(|ev| {
                    json!({
                        "turn_id": ev.turn_id,
                        "action_seq": ev.action_seq,
                        "wave": ev.wave,
                        "av": ev.av,
                        "cycle": ev.cycle,
                        "actor": ev.actor_name,
                        "kind": ev.action_kind,
                        "ability": ev.ability_name,
                        "sp_after": ev.sp_after,
                        "damage": ev.damage_dealt,
                    })
                })
                .collect();
            let payload = json!({
                "mode": "single",
                "source": label,
                "stage_id": spec.stage_id,
                "max_av": max_av,
                "index_ms": idx_ms,
                "build_ms": build_ms,
                "result": metrics_to_json(&metrics),
                "timeline": timeline_json,
            });
            if let Err(e) = std::fs::write(
                json_path,
                serde_json::to_string_pretty(&payload).unwrap_or_default(),
            ) {
                eprintln!("Failed to write JSON {}: {e}", json_path.display());
                return 1;
            }
            println!("  Saved JSON report -> {}", json_path.display());
        }
        return 0;
    }

    // Unified comprehensive auto-solver mode (--auto)
    let solver_priors = crate::beam::SolverPriors::from_setup(&spec);
    // Pre-start `base_sim` once before archetype detection and all downstream rollouts:
    // `start_battle(false)` never reads `policy`, `default_ally_target`, `enemy_target_policy`,
    // or `auto_ult`, so Grid/Probe/Smart/Beam/Guard rollouts clone the already-started state
    // instead of replaying `OnEnterBattle` passives/buffs/relics/techniques on every rollout.
    if !base_sim.battle_started {
        if let Err(e) = base_sim.start_battle(false) {
            eprintln!("Failed to start battle: {e}");
            return 1;
        }
    }
    let mut solver_profile = std::sync::Arc::new(crate::solver::detect_profiles_with_priors(
        &base_sim,
        Some(&solver_priors),
    ));
    let mut seeded_targets = crate::beam::seed_default_ally_targets(&mut base_sim, &solver_profile);
    if !seeded_targets.is_empty() {
        for (actor, cands, _) in &seeded_targets {
            if let Some(best) = cands.first() {
                if let Some(m) = spec.team.iter_mut().find(|m| m.name == *actor) {
                    if m.default_ally_target.is_none() {
                        m.default_ally_target = Some(best.clone());
                    }
                }
            }
        }
        let pairs: Vec<String> = seeded_targets
            .iter()
            .filter_map(|(k, cands, _)| cands.first().map(|v| format!("{k}->{v}")))
            .collect();
        println!("  Seeded Default Targets: [{}]", pairs.join(", "));
    }

    let orig_base_sim = base_sim.clone();
    let mut opening_diffs: Vec<String> = Vec::new();
    if args.optimize_opening || args.optimize_buffs {
        let probe_jobs = args
            .jobs
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            })
            .max(1);
        match optimize_opening_and_buffs(
            &mut loader,
            &spec,
            &base_sim,
            &team_names,
            &args.candidate_policies,
            &pinned,
            &solver_priors,
            max_av,
            args.max_turns,
            probe_jobs,
            args.optimize_opening,
            args.optimize_buffs,
        ) {
            Ok((new_spec, new_sim, diffs, evals, ms)) => {
                spec = new_spec;
                base_sim = new_sim;
                opening_diffs = diffs;
                if !opening_diffs.is_empty() {
                    if !base_sim.battle_started {
                        if let Err(e) = base_sim.start_battle(false) {
                            eprintln!("Failed to start battle after opening change: {e}");
                            return 1;
                        }
                    }
                    solver_profile = std::sync::Arc::new(
                        crate::solver::detect_profiles_with_priors(&base_sim, Some(&solver_priors)),
                    );
                    let extra_seeded =
                        crate::beam::seed_default_ally_targets(&mut base_sim, &solver_profile);
                    if !extra_seeded.is_empty() {
                        seeded_targets.extend(extra_seeded);
                    }
                }
                let diff_str = if opening_diffs.is_empty() {
                    "unchanged".to_string()
                } else {
                    opening_diffs.join(", ")
                };
                println!(
                    "  Opening/Buff Search (configs={evals}, {ms:.1}ms): [{diff_str}]"
                );
            }
            Err(e) => eprintln!("  Opening/Buff Search failed: {e}"),
        }
    }

    let deadline: Option<Instant> = args
        .budget_secs
        .map(|s| t_total + std::time::Duration::from_secs_f64(s.max(1.0)));

    let has_infinite_enemy = solver_profile.signals.has_infinite_enemy;

    let mut grid = generate_policy_grid(&team_names, &args.candidate_policies, &pinned);
    if (deadline.is_some() && grid.len() > 32) || !solver_profile.profiles.is_empty() {
        reorder_grid_heuristic_first(&mut grid, &solver_profile);
    }
    let total_combos = grid.len();
    let n_jobs = args
        .jobs
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .min(total_combos.max(1))
        .max(1);

    let t_search = Instant::now();
    let next_idx = Mutex::new(0usize);
    let results: Mutex<Vec<RolloutMetrics>> = Mutex::new(Vec::with_capacity(total_combos));
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let budget_secs_opt = args.budget_secs;
    let best_clear_av_bits = std::sync::atomic::AtomicU64::new(max_av.to_bits());

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let next_idx = &next_idx;
            let results = &results;
            let first_err = &first_err;
            let grid = &grid;
            let best_clear_av_bits = &best_clear_av_bits;
            let worker_base = base_sim.clone();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if first_err.lock().unwrap().is_some() {
                        break;
                    }
                    let idx = {
                        let mut g = next_idx.lock().unwrap();
                        if *g >= grid.len() {
                            break;
                        }
                        if let Some(bs) = budget_secs_opt {
                            if *g >= 24 && t_search.elapsed().as_secs_f64() >= bs * 0.30 {
                                break;
                            }
                        }
                        let cur = *g;
                        *g += 1;
                        cur
                    };
                    let dyn_max_av = if has_infinite_enemy {
                        max_av
                    } else {
                        f64::from_bits(
                            best_clear_av_bits.load(std::sync::atomic::Ordering::Relaxed),
                        )
                        .min(max_av)
                    };
                    match evaluate_cloned_rollout_score_only(
                        &worker_base,
                        grid[idx].clone(),
                        dyn_max_av,
                        args.max_turns,
                    ) {
                        Ok(m) => {
                            if m.victory && !has_infinite_enemy {
                                let nc = (m.final_av + 0.05).min(max_av);
                                let mut cur =
                                    best_clear_av_bits.load(std::sync::atomic::Ordering::Relaxed);
                                while nc < f64::from_bits(cur) {
                                    match best_clear_av_bits.compare_exchange_weak(
                                        cur,
                                        nc.to_bits(),
                                        std::sync::atomic::Ordering::Relaxed,
                                        std::sync::atomic::Ordering::Relaxed,
                                    ) {
                                        Ok(_) => break,
                                        Err(prev) => cur = prev,
                                    }
                                }
                            }
                            results.lock().unwrap().push(m);
                        }
                        Err(e) => {
                            let mut err_g = first_err.lock().unwrap();
                            if err_g.is_none() {
                                *err_g = Some(e);
                            }
                            break;
                        }
                    }
                })
                .expect("spawn freerun search worker");
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        eprintln!("Search rollout failed: {e}");
        return 1;
    }

    let search_ms = t_search.elapsed().as_secs_f64() * 1000.0;
    let mut ranked_entries: Vec<(RolloutMetrics, Vec<(String, String)>)> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|m| (m, Vec::new()))
        .collect();
    ranked_entries.sort_by(|a, b| {
        compare_rollouts_desc(&a.0, &b.0).then_with(|| a.0.policies.cmp(&b.0.policies))
    });

    // Coupled FriendSelect target × rotation probe:
    // When the primary controllable FriendSelect support has >= 2 non-self candidates,
    // don't lock Phase 1 solely to `first()`. Probe a compact deduped subset (top-64
    // heuristic + top-16 Phase-1 ranked, <= 80 evals per secondary target) for up to 2
    // alternate non-self targets (top-3 total), and promote a secondary target only when
    // it strictly improves clear status, clear AV (> 0.05), or timeout progress.
    let coupled_primary = seeded_targets
        .iter()
        .find(|(_, cands, is_ult)| !*is_ult && cands.len() >= 2)
        .or_else(|| seeded_targets.iter().find(|(_, cands, _)| cands.len() >= 2));
    if let Some((sup, cands, _)) = coupled_primary {
        let t1 = &cands[0];
        let alt_targets: Vec<&String> = cands.iter().skip(1).take(2).collect();
        let prev_best_m = ranked_entries[0].0.clone();
        let alt_grid = build_compact_coupled_probe_grid(&grid, &ranked_entries, 64, 16);
        if !alt_grid.is_empty() {
            let t_probe = Instant::now();
            let mut total_alt_evals = 0usize;
            let mut promoted_alt_entries: Vec<(RolloutMetrics, Vec<(String, String)>)> = Vec::new();
            for t_alt in alt_targets {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
                let mut alt_base = base_sim.clone();
                if let Some(e) = alt_base.world.get_entity_mut(sup) {
                    e.default_ally_target = Some(t_alt.clone());
                }
                let alt_next = Mutex::new(0usize);
                let alt_results: Mutex<Vec<RolloutMetrics>> =
                    Mutex::new(Vec::with_capacity(alt_grid.len()));
                let alt_err: Mutex<Option<String>> = Mutex::new(None);
                let alt_jobs = n_jobs.min(alt_grid.len()).max(1);
                std::thread::scope(|s| {
                    for _ in 0..alt_jobs {
                        let alt_next = &alt_next;
                        let alt_results = &alt_results;
                        let alt_err = &alt_err;
                        let alt_grid = &alt_grid;
                        let best_clear_av_bits = &best_clear_av_bits;
                        let wb = alt_base.clone();
                        std::thread::Builder::new()
                            .stack_size(16 * 1024 * 1024)
                            .spawn_scoped(s, move || loop {
                                if alt_err.lock().unwrap().is_some() {
                                    break;
                                }
                                let idx = {
                                    let mut g = alt_next.lock().unwrap();
                                    if *g >= alt_grid.len() {
                                        break;
                                    }
                                    if let Some(bs) = budget_secs_opt {
                                        if *g >= 24 && t_search.elapsed().as_secs_f64() >= bs * 0.45
                                        {
                                            break;
                                        }
                                    }
                                    let cur = *g;
                                    *g += 1;
                                    cur
                                };
                                let dyn_max_av = if has_infinite_enemy {
                                    max_av
                                } else {
                                    f64::from_bits(
                                        best_clear_av_bits
                                            .load(std::sync::atomic::Ordering::Relaxed),
                                    )
                                    .min(max_av)
                                };
                                match evaluate_cloned_rollout_score_only(
                                    &wb,
                                    alt_grid[idx].clone(),
                                    dyn_max_av,
                                    args.max_turns,
                                ) {
                                    Ok(m) => {
                                        if m.victory && !has_infinite_enemy {
                                            let nc = (m.final_av + 0.05).min(max_av);
                                            let mut cur = best_clear_av_bits
                                                .load(std::sync::atomic::Ordering::Relaxed);
                                            while nc < f64::from_bits(cur) {
                                                match best_clear_av_bits.compare_exchange_weak(
                                                    cur,
                                                    nc.to_bits(),
                                                    std::sync::atomic::Ordering::Relaxed,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                ) {
                                                    Ok(_) => break,
                                                    Err(prev) => cur = prev,
                                                }
                                            }
                                        }
                                        alt_results.lock().unwrap().push(m);
                                    }
                                    Err(e) => {
                                        let mut eg = alt_err.lock().unwrap();
                                        if eg.is_none() {
                                            *eg = Some(e);
                                        }
                                        break;
                                    }
                                }
                            })
                            .expect("spawn coupled target-rotation probe worker");
                    }
                });
                if let Some(e) = alt_err.into_inner().unwrap() {
                    eprintln!("  Coupled Target-Rotation Probe [{sup}->{t_alt}] failed: {e}");
                } else {
                    let alt_out = alt_results.into_inner().unwrap();
                    total_alt_evals += alt_out.len();
                    let promotes = alt_out
                        .iter()
                        .min_by(|a, b| compare_rollouts_desc(a, b))
                        .is_some_and(|alt_best| {
                            is_strict_target_improvement(alt_best, &prev_best_m)
                        });
                    if promotes {
                        let alt_assign = vec![(sup.clone(), t_alt.clone())];
                        promoted_alt_entries
                            .extend(alt_out.into_iter().map(|m| (m, alt_assign.clone())));
                    }
                }
            }
            if total_alt_evals > 0 {
                let probed_list: Vec<&str> = cands.iter().take(3).map(String::as_str).collect();
                if !promoted_alt_entries.is_empty() {
                    ranked_entries.extend(promoted_alt_entries);
                    ranked_entries.sort_by(|a, b| {
                        compare_rollouts_desc(&a.0, &b.0)
                            .then_with(|| a.0.policies.cmp(&b.0.policies))
                            .then_with(|| a.1.cmp(&b.1))
                    });
                    let best_m = &ranked_entries[0].0;
                    let best_tgt = ranked_entries[0]
                        .1
                        .first()
                        .map(|(_, v)| v.as_str())
                        .unwrap_or(t1.as_str());
                    let pol_str: Vec<String> = best_m
                        .policies
                        .iter()
                        .map(|(n, p)| format!("{n}={p}"))
                        .collect();
                    println!(
                        "  Coupled Target-Rotation Probe [{sup}: {}] (evals={total_alt_evals}, {:.1}ms): winner={sup}->{best_tgt} dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) | {}",
                        probed_list.join(" vs "),
                        t_probe.elapsed().as_secs_f64() * 1000.0,
                        best_m.player_damage,
                        best_m.player_damage - prev_best_m.player_damage,
                        best_m.final_av,
                        best_m.final_av - prev_best_m.final_av,
                        pol_str.join(" ")
                    );
                } else {
                    println!(
                        "  Coupled Target-Rotation Probe [{sup}: {}] (evals={total_alt_evals}, {:.1}ms): kept {sup}->{t1} (av={:.2})",
                        probed_list.join(" vs "),
                        t_probe.elapsed().as_secs_f64() * 1000.0,
                        prev_best_m.final_av
                    );
                }
            }
        }
    }

    let (mut ranked, mut ranked_targets): (Vec<RolloutMetrics>, Vec<Vec<(String, String)>>) =
        ranked_entries.into_iter().unzip();

    let sims_per_sec = if search_ms > 0.0 {
        ranked.len() as f64 / (search_ms / 1000.0)
    } else {
        0.0
    };
    let avg_ms = if !ranked.is_empty() {
        search_ms / ranked.len() as f64
    } else {
        0.0
    };

    println!(
        "FreeRun Policy Search [{label}] stage={} max_av={:.1} combos={} jobs={} wall={:.1}ms ({:.2}ms/sim, {:.1} sims/s)",
        spec.stage_id, max_av, total_combos, n_jobs, search_ms, avg_ms, sims_per_sec
    );
    println!(
        "  Setup: index={idx_ms:.1}ms, build={build_ms:.1}ms, total={:.1}ms",
        t_total.elapsed().as_secs_f64() * 1000.0
    );

    let top_n = args.top.min(ranked.len());
    for (rank, m) in ranked.iter().take(top_n).enumerate() {
        let status = if m.victory {
            "WIN "
        } else if m.defeat {
            "LOSS"
        } else {
            "TIME"
        };
        let pol_str: Vec<String> = m
            .policies
            .iter()
            .map(|(n, p)| format!("{n}={p}"))
            .collect();
        println!(
            "  #{:02} [{status}] dmg={:10.0} ({:9.0}/100AV) av={:6.2} c{} w{} ults={:2} | {}",
            rank + 1,
            m.player_damage,
            m.dpav100,
            m.final_av,
            m.final_cycle,
            m.final_wave,
            m.ult_count,
            pol_str.join(" ")
        );
    }

    let mut refined_best: Option<(RolloutMetrics, TurnSimulator)> = None;
    let mut best_decisions: Vec<crate::beam::UltDecision> = Vec::new();
    let mut best_flips: Vec<crate::beam::ActionFlip> = Vec::new();

    if !ranked.is_empty() && deadline.is_none_or(|d| Instant::now() < d) {
        let mut smart_cands: Vec<Vec<(String, String)>> = Vec::new();
        for top_m in ranked.iter().take(2) {
            for (i, (name, pol)) in top_m.policies.iter().enumerate() {
                if pinned.contains_key(name) || pol == "S" {
                    continue;
                }
                let is_controllable = base_sim.world.get_entity(name).is_some_and(|e| {
                    !e.is_memosprite && !e.is_departed && !e.is_countdown
                });
                if !is_controllable {
                    continue;
                }
                let mut cand = top_m.policies.clone();
                cand[i].1 = "S".to_string();
                if !grid.contains(&cand) && !smart_cands.contains(&cand) {
                    smart_cands.push(cand);
                    if smart_cands.len() >= 8 {
                        break;
                    }
                }
            }
            if smart_cands.len() >= 8 {
                break;
            }
        }
        if !smart_cands.is_empty() {
            let t_smart = Instant::now();
            let prev_best = ranked[0].clone();
            let top0_targets = ranked_targets.first().cloned().unwrap_or_default();
            let smart_cutoff =
                crate::beam::upper_bound_av_cutoff(&prev_best, max_av, has_infinite_enemy);
            let s_next = Mutex::new(0usize);
            let s_res: Mutex<Vec<RolloutMetrics>> =
                Mutex::new(Vec::with_capacity(smart_cands.len()));
            let s_jobs = n_jobs.min(smart_cands.len()).max(1);
            let mut smart_base = base_sim.clone();
            for (sup, ally) in &top0_targets {
                if let Some(e) = smart_base.world.get_entity_mut(sup) {
                    e.default_ally_target = Some(ally.clone());
                }
            }
            std::thread::scope(|s| {
                for _ in 0..s_jobs {
                    let s_next = &s_next;
                    let s_res = &s_res;
                    let smart_cands = &smart_cands;
                    let wb = smart_base.clone();
                    std::thread::Builder::new()
                        .stack_size(16 * 1024 * 1024)
                        .spawn_scoped(s, move || loop {
                            let idx = {
                                let mut g = s_next.lock().unwrap();
                                if *g >= smart_cands.len() {
                                    break;
                                }
                                let cur = *g;
                                *g += 1;
                                cur
                            };
                            if let Ok(m) = evaluate_cloned_rollout_score_only(
                                &wb,
                                smart_cands[idx].clone(),
                                smart_cutoff,
                                args.max_turns,
                            ) {
                                s_res.lock().unwrap().push(m);
                            }
                        })
                        .expect("spawn smart-support sweep worker");
                }
            });
            let smart_metrics = s_res.into_inner().unwrap();
            let distinct_smart: Vec<RolloutMetrics> = smart_metrics
                .into_iter()
                .filter(|m| {
                    !ranked.iter().any(|existing| {
                        existing.victory == m.victory
                            && existing.defeat == m.defeat
                            && (existing.final_av - m.final_av).abs() <= AV_TIE_EPS
                            && (existing.player_damage - m.player_damage).abs() < 1.0
                    })
                })
                .collect();
            let smart_evals = smart_cands.len();
            if !distinct_smart.is_empty() {
                let mut merged: Vec<(RolloutMetrics, Vec<(String, String)>)> = ranked
                    .into_iter()
                    .zip(ranked_targets.into_iter())
                    .collect();
                for m in distinct_smart {
                    merged.push((m, top0_targets.clone()));
                }
                merged.sort_by(|a, b| {
                    compare_rollouts_desc(&a.0, &b.0)
                        .then_with(|| a.0.policies.cmp(&b.0.policies))
                        .then_with(|| a.1.cmp(&b.1))
                });
                let (new_ranked, new_targets): (Vec<_>, Vec<_>) = merged.into_iter().unzip();
                ranked = new_ranked;
                ranked_targets = new_targets;
            }
            if compare_rollouts_desc(&ranked[0], &prev_best) == Ordering::Less {
                let pol_str: Vec<String> = ranked[0]
                    .policies
                    .iter()
                    .map(|(n, p)| format!("{n}={p}"))
                    .collect();
                println!(
                    "  Smart-Support Sweep (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) | {}",
                    smart_evals,
                    t_smart.elapsed().as_secs_f64() * 1000.0,
                    ranked[0].player_damage,
                    ranked[0].player_damage - prev_best.player_damage,
                    ranked[0].final_av,
                    ranked[0].final_av - prev_best.final_av,
                    pol_str.join(" ")
                );
            }
        }
    }

    if !ranked.is_empty() {
        // Select up to `beam_seeds` diverse seeds from Phase 1.
        let seeds = select_diverse_seeds(&ranked, args.beam_seeds.max(1), &solver_profile);
        println!("  Archetype Profiles: {}", solver_profile.describe());
        if !solver_priors.is_empty() {
            let mut tags: Vec<String> = Vec::new();
            if !solver_priors.self_aa_on_ult_actors.is_empty() {
                let mut names: Vec<&str> = solver_priors
                    .self_aa_on_ult_actors
                    .iter()
                    .map(String::as_str)
                    .collect();
                names.sort();
                tags.push(format!("selfAA=[{}]", names.join(",")));
            }
            if !solver_priors.team_aa_on_ult_actors.is_empty() {
                let mut names: Vec<&str> = solver_priors
                    .team_aa_on_ult_actors
                    .iter()
                    .map(String::as_str)
                    .collect();
                names.sort();
                tags.push(format!("teamAA=[{}]", names.join(",")));
            }
            println!("  Equipment AA Priors: {}", tags.join(" "));
        }
        let cfg = crate::beam::BeamConfig {
            beam_width: args.beam_width,
            max_windows: args.max_windows,
            av_budget: max_av,
            max_turns: args.max_turns,
            workers: n_jobs,
            priors: solver_priors.clone(),
            profile: solver_profile.clone(),
        };

        for (seed_idx, winner) in seeds.iter().enumerate() {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            let mut seed_cfg = cfg.clone();
            if !args.beam_width_explicit && seeds.len() > 1 {
                seed_cfg.beam_width = if seed_idx == 0 {
                    args.beam_width
                } else {
                    (args.beam_width + 2).min(10)
                };
            }
            if seeds.len() > 1 {
                let pol_s: Vec<String> = winner
                    .policies
                    .iter()
                    .map(|(n, p)| format!("{n}={p}"))
                    .collect();
                println!(
                    "  --- Beam Seed {}/{} (w={}, av={:.2}, dmg={:.0} | {}) ---",
                    seed_idx + 1,
                    seeds.len(),
                    seed_cfg.beam_width,
                    winner.final_av,
                    winner.player_damage,
                    pol_s.join(" ")
                );
            }
            let mut targeted_base = base_sim.clone();
            let seed_target_assign = ranked
                .iter()
                .position(|r| std::ptr::eq(r, *winner))
                .and_then(|i| ranked_targets.get(i))
                .cloned()
                .unwrap_or_default();
            for (sup, ally) in &seed_target_assign {
                if let Some(e) = targeted_base.world.get_entity_mut(sup) {
                    e.default_ally_target = Some(ally.clone());
                }
            }
            if !seed_target_assign.is_empty() {
                let pairs: Vec<String> = seed_target_assign
                    .iter()
                    .map(|(k, v)| format!("{k}->{v}"))
                    .collect();
                println!("  Seed Target Override: [{}]", pairs.join(", "));
            }
            let mut pre_beam_winner = (*winner).clone();
            match crate::beam::sweep_joint_ally_targets(
                &targeted_base,
                &winner.policies,
                &pre_beam_winner,
                &seed_cfg,
            ) {
                Ok(js) => {
                    if !js.best_targets.is_empty() {
                        for (sup, ally) in &js.best_targets {
                            if let Some(e) = targeted_base.world.get_entity_mut(sup) {
                                e.default_ally_target = Some(ally.clone());
                            }
                        }
                        let mut pairs: Vec<String> = js
                            .best_targets
                            .iter()
                            .map(|(k, v)| format!("{k}->{v}"))
                            .collect();
                        pairs.sort();
                        println!(
                            "  Joint Target Sweep (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | targets=[{}]",
                            js.evaluations,
                            js.elapsed_ms,
                            js.best_metrics.player_damage,
                            js.best_metrics.player_damage - pre_beam_winner.player_damage,
                            js.best_metrics.final_av,
                            js.best_metrics.final_av - pre_beam_winner.final_av,
                            js.best_metrics.victory,
                            pairs.join(", ")
                        );
                        pre_beam_winner = js.best_metrics;
                    }
                }
                Err(e) => eprintln!("  Joint Target Sweep failed: {e}"),
            }
            match crate::beam::sweep_enemy_target_policy(
                &targeted_base,
                &winner.policies,
                &pre_beam_winner,
                &seed_cfg,
            ) {
                Ok(es) => {
                    if es.has_changes() {
                        crate::beam::apply_enemy_target_sweep(&mut targeted_base, &es);
                        println!(
                            "  Enemy Target Sweep (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | aim={}",
                            es.evaluations,
                            es.elapsed_ms,
                            es.best_metrics.player_damage,
                            es.best_metrics.player_damage - pre_beam_winner.player_damage,
                            es.best_metrics.final_av,
                            es.best_metrics.final_av - pre_beam_winner.final_av,
                            es.best_metrics.victory,
                            es.describe()
                        );
                        pre_beam_winner = es.best_metrics;
                    }
                }
                Err(e) => eprintln!("  Enemy Target Sweep failed: {e}"),
            }
            let mut beam_cb = |_: usize, _: usize, _: usize, _: &RolloutMetrics| {
                deadline.is_none_or(|d| Instant::now() < d)
            };
            match crate::beam::beam_search_ult_timing_with_progress(
                &targeted_base,
                pre_beam_winner.policies.clone(),
                &seed_cfg,
                Some(&mut beam_cb),
            ) {
                Ok(bres) => {
                    let b_dmg = bres.best_metrics.player_damage;
                    let b_av = bres.best_metrics.final_av;
                    let holds: Vec<String> = bres
                        .best_decisions
                        .iter()
                        .filter(|d| d.choice == crate::beam::UltChoice::Hold)
                        .map(format_hold_decision_short)
                        .collect();
                    let ult_tgts: Vec<String> = bres
                        .best_decisions
                        .iter()
                        .filter_map(|d| {
                            if d.choice == crate::beam::UltChoice::Cast {
                                d.target
                                    .as_ref()
                                    .map(|t| format!("{}->{}@av={:.1}", d.actor, t, d.av))
                            } else {
                                None
                            }
                        })
                        .collect();
                    let ea_flips: Vec<String> = bres
                        .best_turn_flips
                        .iter()
                        .map(|f| {
                            format!(
                                "{}#{}({}->{},av={:.1})",
                                f.actor,
                                f.turn_idx + 1,
                                f.from,
                                f.to,
                                f.av
                            )
                        })
                        .collect();
                    println!(
                        "  Joint Beam Polish (width={}, evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | holds=[{}] | ea_flips=[{}] | ult_targets=[{}]",
                        seed_cfg.beam_width,
                        bres.evaluations,
                        bres.elapsed_ms,
                        b_dmg,
                        b_dmg - pre_beam_winner.player_damage,
                        b_av,
                        b_av - pre_beam_winner.final_av,
                        bres.best_metrics.victory,
                        holds.join(", "),
                        ea_flips.join(", "),
                        ult_tgts.join(", ")
                    );

                    let primary_refined = run_post_beam_refine_chain(
                        &targeted_base,
                        &pre_beam_winner.policies,
                        crate::beam::BeamCandidate {
                            metrics: bres.best_metrics,
                            summary: bres.best_summary,
                            sim: bres.best_sim,
                            decisions: bres.best_decisions,
                            turn_flips: bres.best_turn_flips,
                        },
                        &seed_cfg,
                        deadline,
                        2,
                        "",
                    );
                    let mut final_m = primary_refined.metrics;
                    let mut final_sum = primary_refined.summary;
                    let mut final_sim = primary_refined.sim;
                    let mut seed_decisions = primary_refined.decisions;
                    let mut combined_flips = primary_refined.flips;

                    if let Some(ru) = bres.runner_up {
                        if deadline.is_none_or(|d| Instant::now() < d) {
                            let ru_av = ru.metrics.final_av;
                            let ru_dmg = ru.metrics.player_damage;
                            let ru_holds: Vec<String> = ru
                                .decisions
                                .iter()
                                .filter(|d| d.choice == crate::beam::UltChoice::Hold)
                                .map(format_hold_decision_short)
                                .collect();
                            let ru_flips: Vec<String> = ru
                                .turn_flips
                                .iter()
                                .map(|f| {
                                    format!(
                                        "{}#{}({}->{},av={:.1})",
                                        f.actor,
                                        f.turn_idx + 1,
                                        f.from,
                                        f.to,
                                        f.av
                                    )
                                })
                                .collect();
                            println!(
                                "  [Top-2 Beam Runner-Up] dmg={ru_dmg:.0} av={ru_av:.2} win={} | holds=[{}] | ea_flips=[{}]",
                                ru.metrics.victory,
                                ru_holds.join(", "),
                                ru_flips.join(", ")
                            );
                            let ru_refined = run_post_beam_refine_chain(
                                &targeted_base,
                                &pre_beam_winner.policies,
                                ru,
                                &seed_cfg,
                                deadline,
                                1,
                                "[Runner-Up] ",
                            );
                            if compare_rollouts_desc(&ru_refined.metrics, &final_m)
                                == Ordering::Less
                            {
                                println!(
                                    "  [Top-2 Beam Winner] runner-up improved {:.2} -> {:.2} AV (dmg {:.0} -> {:.0})",
                                    final_m.final_av,
                                    ru_refined.metrics.final_av,
                                    final_m.player_damage,
                                    ru_refined.metrics.player_damage
                                );
                                final_m = ru_refined.metrics;
                                final_sum = ru_refined.summary;
                                final_sim = ru_refined.sim;
                                seed_decisions = ru_refined.decisions;
                                combined_flips = ru_refined.flips;
                            }
                        }
                    }

                    // Direct-Seed Refine Track: run a fast un-Beamed refine chain directly from the
                    // raw top-2 diverse seeds (`decisions=[]`, `turn_flips=[]`) to discover coupled
                    // 2-move SP swaps + event-anchored ult holds without Beam myopic lock-in.
                    if seed_idx < 2 && deadline.is_none_or(|d| Instant::now() < d) {
                        let t_ds = Instant::now();
                        let mut ds_sim = targeted_base.clone();
                        for (name, pol) in &pre_beam_winner.policies {
                            if let Some(e) = ds_sim.world.get_entity_mut(name) {
                                e.policy = pol.clone();
                                e.policy_index = 0;
                            }
                        }
                        ds_sim.auto_ult = true;
                        ds_sim.world.auto_ult = true;
                        if let Ok(ds_sum) = ds_sim.run_until_av(max_av, args.max_turns) {
                            let ds_m = collect_metrics(
                                &ds_sim,
                                &ds_sum,
                                pre_beam_winner.policies.clone(),
                                t_ds.elapsed().as_secs_f64() * 1000.0,
                            );
                            let ds_refined = run_post_beam_refine_chain(
                                &targeted_base,
                                &pre_beam_winner.policies,
                                crate::beam::BeamCandidate {
                                    metrics: ds_m,
                                    summary: ds_sum,
                                    sim: ds_sim,
                                    decisions: Vec::new(),
                                    turn_flips: Vec::new(),
                                },
                                &seed_cfg,
                                deadline,
                                1,
                                "[Direct-Seed] ",
                            );
                            if compare_rollouts_desc(&ds_refined.metrics, &final_m)
                                == Ordering::Less
                            {
                                println!(
                                    "  [Direct-Seed Winner] un-Beamed refine improved {:.2} -> {:.2} AV (dmg {:.0} -> {:.0})",
                                    final_m.final_av,
                                    ds_refined.metrics.final_av,
                                    final_m.player_damage,
                                    ds_refined.metrics.player_damage
                                );
                                final_m = ds_refined.metrics;
                                final_sum = ds_refined.summary;
                                final_sim = ds_refined.sim;
                                seed_decisions = ds_refined.decisions;
                                combined_flips = ds_refined.flips;
                            }
                        }
                    }

                    let mut global_changes: Vec<(String, String)> = Vec::new();
                    match crate::beam::refine_ally_targets(
                        &targeted_base,
                        &pre_beam_winner.policies,
                        &seed_decisions,
                        (final_m.clone(), final_sum.clone(), final_sim.clone()),
                        &seed_cfg,
                    ) {
                        Ok(tres) => {
                            let tb = &tres.best_metrics;
                            let chs: Vec<String> = tres
                                .changes
                                .iter()
                                .map(|c| format!("{}:{}->{}", c.actor, c.scope, c.target))
                                .collect();
                            println!(
                                "  FriendSelect Target Refine (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | targets=[{}]",
                                tres.evaluations,
                                tres.elapsed_ms,
                                tb.player_damage,
                                tb.player_damage - final_m.player_damage,
                                tb.final_av,
                                tb.final_av - final_m.final_av,
                                tb.victory,
                                chs.join(", ")
                            );
                            global_changes = tres
                                .changes
                                .iter()
                                .filter(|c| c.scope == "全局单体目标")
                                .map(|c| (c.actor.clone(), c.target.clone()))
                                .collect();
                            final_m = tres.best_metrics;
                            final_sim = tres.best_sim;
                        }
                        Err(e) => eprintln!("  FriendSelect Target Refine failed: {e}"),
                    }

                    if !global_changes.is_empty() {
                        let mut retargeted_base = targeted_base.clone();
                        for (sup, ally) in &global_changes {
                            if let Some(e) = retargeted_base.world.get_entity_mut(sup) {
                                e.default_ally_target = Some(ally.clone());
                            }
                        }
                        let p5_cfg = crate::beam::BeamConfig {
                            beam_width: seed_cfg.beam_width.min(4),
                            max_windows: seed_cfg.max_windows.min(20),
                            av_budget: if final_m.victory && !has_infinite_enemy {
                                (final_m.final_av + 15.0).min(seed_cfg.av_budget)
                            } else {
                                seed_cfg.av_budget
                            },
                            max_turns: seed_cfg.max_turns,
                            workers: seed_cfg.workers,
                            priors: seed_cfg.priors.clone(),
                            profile: seed_cfg.profile.clone(),
                        };
                        match crate::beam::beam_search_ult_timing(
                            &retargeted_base,
                            pre_beam_winner.policies.clone(),
                            &p5_cfg,
                        ) {
                            Ok(p5) => {
                                if compare_rollouts_desc(&p5.best_metrics, &final_m)
                                    == Ordering::Less
                                {
                                    let p5_holds: Vec<String> = p5
                                        .best_decisions
                                        .iter()
                                        .filter(|d| d.choice == crate::beam::UltChoice::Hold)
                                        .map(format_hold_decision_short)
                                        .collect();
                                    println!(
                                        "  Post-Target Beam Polish (width={}, evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | holds=[{}]",
                                        p5_cfg.beam_width,
                                        p5.evaluations,
                                        p5.elapsed_ms,
                                        p5.best_metrics.player_damage,
                                        p5.best_metrics.player_damage - final_m.player_damage,
                                        p5.best_metrics.final_av,
                                        p5.best_metrics.final_av - final_m.final_av,
                                        p5.best_metrics.victory,
                                        p5_holds.join(", ")
                                    );
                                    final_m = p5.best_metrics;
                                    final_sim = p5.best_sim;
                                    seed_decisions = p5.best_decisions;
                                    combined_flips = p5.best_turn_flips;
                                }
                            }
                            Err(e) => eprintln!("  Post-Target Beam Polish failed: {e}"),
                        }
                    }

                    let is_better = refined_best
                        .as_ref()
                        .map_or(true, |(cur, _)| {
                            compare_rollouts_desc(&final_m, cur) == Ordering::Less
                        });
                    if is_better {
                        refined_best = Some((final_m, final_sim));
                        best_decisions = seed_decisions;
                        best_flips = combined_flips;
                    }
                }
                Err(e) => eprintln!("  Beam Ult Polish failed: {e}"),
            }
        }
        if !opening_diffs.is_empty() && deadline.is_none_or(|d| Instant::now() < d) {
            // Monotonic guard: also verify the best policy on the original log opening/buffs
            // so coarse opening probing never causes a regression vs baseline opening.
            let orig_probe_pols: Vec<Vec<(String, String)>> = if deadline.is_some() {
                let mut v: Vec<Vec<(String, String)>> = ranked
                    .iter()
                    .take(8)
                    .map(|m| m.policies.clone())
                    .collect();
                for p in grid.iter().take(24) {
                    if !v.contains(p) {
                        v.push(p.clone());
                    }
                }
                v
            } else {
                grid.clone()
            };
            let orig_next = Mutex::new(0usize);
            let orig_res: Mutex<Vec<RolloutMetrics>> =
                Mutex::new(Vec::with_capacity(orig_probe_pols.len()));
            std::thread::scope(|s| {
                for _ in 0..n_jobs.min(orig_probe_pols.len().max(1)).max(1) {
                    let orig_next = &orig_next;
                    let orig_res = &orig_res;
                    let orig_probe_pols = &orig_probe_pols;
                    let wb = orig_base_sim.clone();
                    std::thread::Builder::new()
                        .stack_size(16 * 1024 * 1024)
                        .spawn_scoped(s, move || loop {
                            let idx = {
                                let mut g = orig_next.lock().unwrap();
                                if *g >= orig_probe_pols.len() {
                                    break;
                                }
                                let c = *g;
                                *g += 1;
                                c
                            };
                            if let Ok(m) = evaluate_cloned_rollout_score_only(
                                &wb,
                                orig_probe_pols[idx].clone(),
                                max_av,
                                args.max_turns,
                            ) {
                                orig_res.lock().unwrap().push(m);
                            }
                        })
                        .expect("spawn monotonic guard probe");
                }
            });
            let mut orig_ranked = orig_res.into_inner().unwrap();
            orig_ranked.sort_by(|a, b| {
                compare_rollouts_desc(a, b).then_with(|| a.policies.cmp(&b.policies))
            });
            if !orig_ranked.is_empty() {
                let orig_seeds =
                    select_diverse_seeds(&orig_ranked, args.beam_seeds.max(1), &solver_profile);

                let mut orig_best: Option<(
                    RolloutMetrics,
                    TurnSimulator,
                    Vec<crate::beam::UltDecision>,
                    Vec<crate::beam::ActionFlip>,
                )> = None;
                let orig_seed_len = orig_seeds.len();
                for (orig_seed_idx, orig_winner) in orig_seeds.into_iter().enumerate() {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        break;
                    }
                    let mut orig_seed_cfg = cfg.clone();
                    if !args.beam_width_explicit && orig_seed_len > 1 {
                        orig_seed_cfg.beam_width = if orig_seed_idx == 0 {
                            args.beam_width
                        } else {
                            (args.beam_width + 2).min(10)
                        };
                    }
                    let mut orig_targeted = orig_base_sim.clone();
                    let mut orig_pre = orig_winner.clone();
                    if let Ok(js) = crate::beam::sweep_joint_ally_targets(
                        &orig_targeted,
                        &orig_pre.policies,
                        &orig_pre,
                        &orig_seed_cfg,
                    ) {
                        for (sup, ally) in &js.best_targets {
                            if let Some(e) = orig_targeted.world.get_entity_mut(sup) {
                                e.default_ally_target = Some(ally.clone());
                            }
                        }
                        orig_pre = js.best_metrics;
                    }
                    if let Ok(es) = crate::beam::sweep_enemy_target_policy(
                        &orig_targeted,
                        &orig_pre.policies,
                        &orig_pre,
                        &orig_seed_cfg,
                    ) {
                        if es.has_changes() {
                            crate::beam::apply_enemy_target_sweep(&mut orig_targeted, &es);
                            orig_pre = es.best_metrics;
                        }
                    }
                    let mut ob_cb = |_: usize, _: usize, _: usize, _: &RolloutMetrics| {
                        deadline.is_none_or(|d| Instant::now() < d)
                    };
                    if let Ok(ob) = crate::beam::beam_search_ult_timing_with_progress(
                        &orig_targeted,
                        orig_pre.policies.clone(),
                        &orig_seed_cfg,
                        Some(&mut ob_cb),
                    ) {
                        let mut om = ob.best_metrics;
                        let mut osum = ob.best_summary;
                        let mut osim = ob.best_sim;
                        let mut odec = ob.best_decisions;
                        let mut oflips = ob.best_turn_flips;
                        if let Ok(orres) = crate::beam::refine_per_action_ea_with_flips(
                            &orig_targeted,
                            &orig_pre.policies,
                            &odec,
                            &oflips,
                            (om.clone(), osum.clone(), osim.clone()),
                            &orig_seed_cfg,
                            2,
                        ) {
                            if !orres.flips.is_empty() {
                                oflips.extend(orres.flips);
                            }
                            om = orres.best_metrics;
                            osum = orres.best_summary;
                            osim = orres.best_sim;
                        }
                        if let Ok(oures) = crate::beam::refine_ult_delays(
                            &orig_targeted,
                            &orig_pre.policies,
                            &odec,
                            &oflips,
                            (om.clone(), osum.clone(), osim.clone()),
                            &orig_seed_cfg,
                            deadline,
                        ) {
                            if !oures.added_holds.is_empty() {
                                odec.extend(oures.added_holds);
                                om = oures.best_metrics;
                                osim = oures.best_sim;
                            }
                        }
                        let is_better_orig = orig_best
                            .as_ref()
                            .is_none_or(|(cur, _, _, _)| {
                                compare_rollouts_desc(&om, cur) == Ordering::Less
                            });
                        if is_better_orig {
                            orig_best = Some((om, osim, odec, oflips));
                        }
                    }
                }
                if let Some((om, osim, odec, oflips)) = orig_best {
                    let beats_opt = refined_best.as_ref().map_or(true, |(cur, _)| {
                        compare_rollouts_desc(&om, cur) == Ordering::Less
                    });
                    if beats_opt {
                        println!(
                            "  [Monotonic Guard] 原日志开局更优 (dmg={:.0} av={:.2} win={})，已自动切回原开局条件",
                            om.player_damage, om.final_av, om.victory
                        );
                        refined_best = Some((om, osim));
                        best_decisions = odec;
                        best_flips = oflips;
                        opening_diffs.clear();
                    }
                }
            }
        }
        if seeds.len() > 1 {
            if let Some((ref best_m, _)) = refined_best {
                println!(
                    "  >>> Multi-Seed Best: dmg={:.0} av={:.2} c{} w{} win={}",
                    best_m.player_damage,
                    best_m.final_av,
                    best_m.final_cycle,
                    best_m.final_wave,
                    best_m.victory
                );
            }
        }
        if args.ai_coach {
            if let Some((mut best_m, mut best_sim)) = refined_best.take() {
                match crate::llm::LlmConfig::load() {
                    Ok(llm_cfg) => {
                        let mut coach_history: Vec<String> = Vec::new();
                        let coach_cfg = crate::beam::BeamConfig {
                            beam_width: args.beam_width.clamp(1, 6),
                            max_windows: args.max_windows,
                            av_budget: max_av,
                            max_turns: args.max_turns,
                            workers: n_jobs,
                            priors: solver_priors.clone(),
                            profile: solver_profile.clone(),
                        };
                        for round in 1..=args.ai_rounds {
                            let cur_audit = hsr_kernel::audit::audit_turn_log(&best_sim);
                            let mut cur_allies: FxHashMap<String, String> = FxHashMap::default();
                            let mut cur_aim = "boss".to_string();
                            for e in &best_sim.world.entities {
                                if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                                    if let Some(ref t) = e.default_ally_target {
                                        cur_allies.insert(e.name.clone(), t.clone());
                                    }
                                    if let Some(ref a) = e.enemy_target_policy {
                                        cur_aim = a.clone();
                                    }
                                }
                            }
                            let report = crate::llm::build_coach_report(
                                spec.stage_id,
                                max_av,
                                &best_sim,
                                &best_m,
                                &best_m.policies,
                                &cur_allies,
                                &cur_aim,
                                &valid_targets_by_member,
                                &cur_audit,
                                &coach_history,
                            );
                            match crate::llm::coach_propose_candidates(&llm_cfg, &report) {
                                Ok(prop) => {
                                    println!(
                                        "  [AI Coach Round {}/{}] {}",
                                        round, args.ai_rounds, prop.analysis
                                    );
                                    let mut improved_this_round = false;
                                    for (ci, hyp) in prop.candidates.iter().enumerate() {
                                        let mut cbase = base_sim.clone();
                                        let mut cand_pols: Vec<(String, String)> =
                                            best_m.policies.clone();
                                        for (nm, pol) in &mut cand_pols {
                                            if let Some(np) = hyp.policies.get(nm) {
                                                *pol = np.clone();
                                            }
                                        }
                                        for e in &mut cbase.world.entities {
                                            if let Some(t) = hyp.ally_targets.get(&e.name) {
                                                e.default_ally_target = Some(t.clone());
                                            }
                                            if let Some(seq) = hyp.ally_target_sequences.get(&e.name)
                                            {
                                                e.ally_target_sequence = seq.clone();
                                            }
                                            if !e.is_enemy && !e.is_countdown && !e.is_battle_event
                                            {
                                                if let Some(ref aim) = hyp.enemy_target_policy {
                                                    e.enemy_target_policy = Some(aim.clone());
                                                }
                                                if !hyp.wave_enemy_target_policies.is_empty() {
                                                    e.wave_enemy_target_policies =
                                                        hyp.wave_enemy_target_policies.clone();
                                                }
                                            }
                                        }
                                        let mut r_cfg = coach_cfg.clone();
                                        if best_m.victory {
                                            r_cfg.av_budget = (best_m.final_av + 1.0).min(max_av);
                                        }
                                        match crate::beam::beam_search_ult_timing(
                                            &cbase, cand_pols.clone(), &r_cfg,
                                        ) {
                                            Ok(bres) => {
                                                let cm = bres.best_metrics;
                                                let csim = bres.best_sim;
                                                let caudit =
                                                    hsr_kernel::audit::audit_turn_log(&csim);
                                                let better = caudit.passed
                                                    && compare_rollouts_desc(&cm, &best_m)
                                                        == Ordering::Less;
                                                let tag = if better {
                                                    "ACCEPTED"
                                                } else if !caudit.passed {
                                                    "REJECTED(AUDIT)"
                                                } else {
                                                    "REJECTED"
                                                };
                                                let pol_desc: Vec<String> = cand_pols
                                                    .iter()
                                                    .map(|(n, p)| format!("{n}={p}"))
                                                    .collect();
                                                println!(
                                                    "    Cand #{}: [{}] av={:.2} dmg={:.0} win={} | {} | {}",
                                                    ci + 1,
                                                    tag,
                                                    cm.final_av,
                                                    cm.player_damage,
                                                    cm.victory,
                                                    pol_desc.join(" "),
                                                    hyp.reason
                                                );
                                                coach_history.push(format!(
                                                    "{} aim={} allies={:?} => av={:.2} dmg={:.0} win={} ({})",
                                                    pol_desc.join(" "),
                                                    hyp.enemy_target_policy
                                                        .as_deref()
                                                        .unwrap_or("boss"),
                                                    hyp.ally_targets,
                                                    cm.final_av,
                                                    cm.player_damage,
                                                    cm.victory,
                                                    tag
                                                ));
                                                if better {
                                                    best_m = cm;
                                                    best_sim = csim;
                                                    improved_this_round = true;
                                                }
                                            }
                                            Err(e) => {
                                                eprintln!("    Cand #{} failed: {e}", ci + 1);
                                            }
                                        }
                                    }
                                    if !improved_this_round && round >= 2 {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    eprintln!("  [AI Coach Round {round}] 失败: {e}");
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => eprintln!("  [AI Coach] {e}"),
                }
                refined_best = Some((best_m, best_sim));
            }
        }
        if let Some((ref best_m, ref best_sim)) = refined_best {
            let actual_parts: Vec<String> = best_m
                .policies
                .iter()
                .map(|(n, _)| {
                    format!(
                        "{}: {}",
                        n,
                        crate::llm::format_actual_action_sequence(best_sim, n)
                    )
                })
                .collect();
            println!("  Actual Actions: {}", actual_parts.join(" | "));
            let human_summary = summarize_human_strategy(
                best_sim,
                &best_m.policies,
                &best_decisions,
                &best_flips,
                &opening_diffs,
            );
            println!("=== 实战打法摘要 ===");
            for line in &human_summary {
                println!("  - {line}");
            }
            let audit = hsr_kernel::audit::audit_turn_log(best_sim);
            println!(
                "  Legality Audit: {} (errors={}, warnings={}, notices={})",
                if audit.passed { "PASS" } else { "FAIL" },
                audit.error_count,
                audit.warning_count,
                audit.notice_count
            );
            for iss in &audit.issues {
                println!("    [{:?}/{}] {}", iss.severity, iss.code, iss.message);
            }
            if args.ai_guide {
                match crate::llm::LlmConfig::load() {
                    Ok(llm_cfg) => {
                        let mut cur_allies: FxHashMap<String, String> = FxHashMap::default();
                        let mut cur_aim = "boss".to_string();
                        for e in &best_sim.world.entities {
                            if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                                if let Some(ref t) = e.default_ally_target {
                                    cur_allies.insert(e.name.clone(), t.clone());
                                }
                                if let Some(ref a) = e.enemy_target_policy {
                                    cur_aim = a.clone();
                                }
                            }
                        }
                        match crate::llm::generate_rotation_guide(
                            &llm_cfg,
                            best_sim,
                            best_m,
                            &audit,
                            &best_m.policies,
                            &cur_allies,
                            &cur_aim,
                        ) {
                            Ok(guide) => {
                                println!("\n=== AI 实机抄作业要点 ===\n{guide}\n");
                            }
                            Err(e) => eprintln!("  [AI Guide] 失败: {e}"),
                        }
                    }
                    Err(e) => eprintln!("  [AI Guide] {e}"),
                }
            }
        }
    }

    if args.timeline {
        if let Some((_, ref sim)) = refined_best {
            println!("  Refined Timeline ({} actions):", sim.turn_log.len());
            for ev in &sim.turn_log {
                println!(
                    "    av={:7.2} c{} w{} {:<12} {:<10} sp={} dmg={:10.0}  {}",
                    ev.av,
                    ev.cycle,
                    ev.wave,
                    ev.actor_name,
                    ev.action_kind,
                    ev.sp_after,
                    ev.damage_dealt,
                    ev.ability_name
                );
            }
            println!("  End State:");
            for e in &sim.world.entities {
                if e.is_countdown || e.is_stage_controller || e.is_battle_event {
                    continue;
                }
                if e.is_enemy {
                    if e.current_hp > 0.0 || e.is_infinite_hp {
                        println!(
                            "    [ENEMY ] {:<16} hp={:.0}/{:.0} inf={} lock={:.2} phase={}/{} tough={:.0}/{:.0}",
                            e.name,
                            e.current_hp,
                            e.base_max_hp,
                            e.is_infinite_hp,
                            e.hp_lock_ratio,
                            e.monster_phase,
                            e.max_phase,
                            e.current_toughness,
                            e.max_toughness
                        );
                    }
                } else {
                    let req = sim.ultimate_energy_required(&e.name);
                    let can_u = sim.can_cast_ultimate(&e.name);
                    println!(
                        "    [PLAYER] {:<16} hp={:.0}/{:.0} ep={:.1}/{:.1} req={:.1} can_ult={} usable03={}",
                        e.name,
                        e.current_hp,
                        e.base_max_hp,
                        e.energy,
                        e.max_energy,
                        req,
                        can_u,
                        sim.is_skill_usable_ref(&e.name, "Skill03")
                    );
                }
            }
        }
    }

    if let Some(ref json_path) = args.json_out {
        let top_json: Vec<Value> = ranked.iter().take(top_n).map(metrics_to_json).collect();
        let mut payload = json!({
            "mode": "search",
            "source": label,
            "stage_id": spec.stage_id,
            "max_av": max_av,
            "total_combos": total_combos,
            "jobs": n_jobs,
            "index_ms": idx_ms,
            "build_ms": build_ms,
            "search_ms": search_ms,
            "avg_ms_per_sim": avg_ms,
            "sims_per_sec": sims_per_sec,
            "top": top_json,
            "opening_diffs": opening_diffs,
        });
        if let Some((ref m, ref sim)) = refined_best {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("refined".to_string(), metrics_to_json(m));
                let human_summary = summarize_human_strategy(
                    sim,
                    &m.policies,
                    &best_decisions,
                    &best_flips,
                    &opening_diffs,
                );
                obj.insert("human_summary".to_string(), json!(human_summary));
                let audit = hsr_kernel::audit::audit_turn_log(sim);
                if let Ok(audit_val) = serde_json::to_value(&audit) {
                    obj.insert("audit".to_string(), audit_val);
                }
                if args.timeline {
                    let tl: Vec<Value> = sim
                        .turn_log
                        .iter()
                        .map(|ev| {
                            json!({
                                "av": ev.av,
                                "cycle": ev.cycle,
                                "wave": ev.wave,
                                "actor": ev.actor_name,
                                "action_kind": ev.action_kind,
                                "ability_name": ev.ability_name,
                                "sp_after": ev.sp_after,
                                "damage": ev.damage_dealt,
                                "targets": ev.targets,
                            })
                        })
                        .collect();
                    obj.insert("refined_timeline".to_string(), Value::Array(tl));
                }
            }
        }
        if let Err(e) = std::fs::write(
            json_path,
            serde_json::to_string_pretty(&payload).unwrap_or_default(),
        ) {
            eprintln!("Failed to write JSON {}: {e}", json_path.display());
            return 1;
        }
        println!("  Saved JSON report -> {}", json_path.display());
    }

    0
}

#[derive(Debug)]
pub struct BenchArgs {
    pub config: Option<PathBuf>,
    pub iters: usize,
    pub av: f64,
    pub max_turns: usize,
    pub jobs: Option<usize>,
}

pub fn parse_bench_args(raw: &[String]) -> Result<BenchArgs, String> {
    let mut out = BenchArgs {
        config: None,
        iters: 32,
        av: 150.0,
        max_turns: 400,
        jobs: None,
    };
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--config" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --config")?;
                out.config = Some(PathBuf::from(v));
            }
            "--iters" | "-n" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --iters")?;
                out.iters = v.parse().map_err(|_| format!("invalid --iters: {v}"))?;
            }
            "--av" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av")?;
                out.av = v.parse().map_err(|_| format!("invalid --av: {v}"))?;
            }
            "--max-turns" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --max-turns")?;
                out.max_turns = v.parse().map_err(|_| format!("invalid --max-turns: {v}"))?;
            }
            "--jobs" | "-j" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --jobs")?;
                out.jobs = Some(v.parse().map_err(|_| format!("invalid --jobs: {v}"))?);
            }
            "-h" | "--help" => return Err(String::new()),
            arg if !arg.starts_with('-') && out.config.is_none() => {
                out.config = Some(PathBuf::from(arg));
            }
            other => return Err(format!("unknown bench argument: {other}")),
        }
        i += 1;
    }
    if out.iters == 0 {
        return Err("--iters must be >= 1".to_string());
    }
    Ok(out)
}

pub fn run_bench(repo_root: &Path, args: &BenchArgs) -> i32 {
    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let t_idx = Instant::now();
    let ability_index = match AbilityIndex::load_from_root(&data_root) {
        Ok(idx) => Arc::new(idx),
        Err(e) => {
            eprintln!("Failed to load AbilityIndex: {e}");
            return 2;
        }
    };
    let idx_ms = t_idx.elapsed().as_secs_f64() * 1000.0;

    let targets: Vec<PathBuf> = if let Some(ref cfg) = args.config {
        vec![cfg.clone()]
    } else {
        let mut found = Vec::new();
        if let Ok(rd) = std::fs::read_dir(repo_root.join("examples")) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    found.push(p);
                }
            }
        }
        found.sort();
        if found.is_empty() {
            eprintln!("hsr bench requires --config <path.json> or examples/*.json");
            return 2;
        }
        found
    };

    let n_jobs = args
        .jobs
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .min(args.iters.max(1))
        .max(1);

    println!(
        "Pure-Rust FreeRun Benchmark: cases={} iters/case={} av={:.1} jobs={} (AbilityIndex={idx_ms:.1}ms)",
        targets.len(),
        args.iters,
        args.av,
        n_jobs
    );

    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(&ability_index));
    let mut total_sims = 0usize;
    let mut total_rollout_ms = 0.0_f64;

    for (ci, cfg_path) in targets.iter().enumerate() {
        let short = cfg_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let raw = match std::fs::read_to_string(cfg_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[{:02}/{:02}] ERR  {short:<26} failed to read config: {e}", ci + 1, targets.len());
                return 1;
            }
        };
        let spec: BattleSetupSpec = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[{:02}/{:02}] ERR  {short:<26} invalid config JSON: {e}", ci + 1, targets.len());
                return 1;
            }
        };
        let t_build = Instant::now();
        let mut base_sim = match build_battle(&mut loader, &spec) {
            Ok(sim) => sim,
            Err(e) => {
                eprintln!("[{:02}/{:02}] ERR  {short:<26} {e}", ci + 1, targets.len());
                return 1;
            }
        };
        if let Err(e) = base_sim.start_battle(false) {
            eprintln!("[{:02}/{:02}] ERR  {short:<26} {e}", ci + 1, targets.len());
            return 1;
        }
        let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
        let policies: Vec<(String, String)> = spec
            .team
            .iter()
            .map(|m| (m.name.clone(), m.policy.clone()))
            .collect();

        let t_run = Instant::now();
        let next_idx = Mutex::new(0usize);
        let dmgs: Mutex<Vec<f64>> = Mutex::new(Vec::with_capacity(args.iters));
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let sample_turns: Mutex<i64> = Mutex::new(0);

        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let next_idx = &next_idx;
                let dmgs = &dmgs;
                let first_err = &first_err;
                let sample_turns = &sample_turns;
                let worker_base = base_sim.clone();
                let policies = &policies;
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        {
                            let mut g = next_idx.lock().unwrap();
                            if *g >= args.iters {
                                break;
                            }
                            *g += 1;
                        }
                        match evaluate_cloned_rollout_score_only(&worker_base, policies.clone(), args.av, args.max_turns) {
                            Ok(m) => {
                                dmgs.lock().unwrap().push(m.player_damage);
                                *sample_turns.lock().unwrap() = m.total_turns;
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
                    .expect("spawn bench worker");
            }
        });

        if let Some(e) = first_err.into_inner().unwrap() {
            eprintln!("[{:02}/{:02}] ERR  {short:<26} {e}", ci + 1, targets.len());
            return 1;
        }
        let wall_ms = t_run.elapsed().as_secs_f64() * 1000.0;
        let all_dmgs = dmgs.into_inner().unwrap();
        let min_d = all_dmgs.iter().copied().fold(f64::INFINITY, f64::min);
        let max_d = all_dmgs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let det_ok = (max_d - min_d).abs() < 1e-6;
        let sims_per_sec = if wall_ms > 0.0 {
            args.iters as f64 / (wall_ms / 1000.0)
        } else {
            0.0
        };
        let ms_per_sim = wall_ms / args.iters as f64;
        let turns = *sample_turns.lock().unwrap();

        println!(
            "[{:02}/{:02}] {short:<26} build={build_ms:6.1}ms  wall={wall_ms:7.1}ms  {ms_per_sim:5.2}ms/sim ({sims_per_sec:6.1} sims/s)  turns={turns:2} dmg={max_d:10.0} det={}",
            ci + 1,
            targets.len(),
            if det_ok { "OK" } else { "DRIFT" }
        );
        if !det_ok {
            eprintln!("  WARNING: clone non-determinism detected! min={min_d:.4} max={max_d:.4}");
            return 1;
        }
        total_sims += args.iters;
        total_rollout_ms += wall_ms;
    }

    if targets.len() > 1 {
        let agg_sps = if total_rollout_ms > 0.0 {
            total_sims as f64 / (total_rollout_ms / 1000.0)
        } else {
            0.0
        };
        println!(
            "\nAggregate: {total_sims} rollouts in {total_rollout_ms:.1}ms ({:.2}ms/sim, {agg_sps:.1} sims/s, jobs={n_jobs})",
            total_rollout_ms / total_sims.max(1) as f64
        );
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_policy_presets_and_sequences() {
        assert_eq!(normalize_policy("skill").unwrap(), "E");
        assert_eq!(normalize_policy("basic").unwrap(), "A");
        assert_eq!(normalize_policy("skill-every-2").unwrap(), "EA");
        assert_eq!(normalize_policy("skill-every-3").unwrap(), "EAA");
        assert_eq!(normalize_policy("basic-every-2").unwrap(), "AE");
        assert_eq!(normalize_policy("basic-every-3").unwrap(), "AEA");
        assert_eq!(normalize_policy(" eea ").unwrap(), "EEA");
        assert_eq!(normalize_policy("s").unwrap(), "S");
        assert_eq!(normalize_policy("support").unwrap(), "S");
        assert_eq!(normalize_policy("smart-support").unwrap(), "S");
        assert!(normalize_policy("").is_err());
        assert!(normalize_policy("EXA").is_err());
    }

    #[test]
    fn test_generate_policy_grid_with_pinned_member() {
        let team = vec![
            "Castorice".to_string(),
            "Sunday".to_string(),
            "Tribbie".to_string(),
        ];
        let cands = vec!["E".to_string(), "EA".to_string()];
        let mut pinned = BTreeMap::new();
        pinned.insert("Sunday".to_string(), "E".to_string());

        let grid = generate_policy_grid(&team, &cands, &pinned);
        assert_eq!(grid.len(), 4);
        assert!(grid
            .iter()
            .all(|row| row[1] == ("Sunday".to_string(), "E".to_string())));
    }

    #[test]
    fn test_compare_rollouts_desc_ranking() {
        let make = |victory: bool, final_av: f64, dmg: f64| RolloutMetrics {
            policies: vec![],
            victory,
            defeat: false,
            final_av,
            final_cycle: 0,
            final_wave: 1,
            wave_clear_avs: vec![],
            remaining_enemy_hp_ratio: if victory { 0.0 } else { 0.5 },
            total_turns: 10,
            total_actions: 12,
            ult_count: 2,
            player_damage: dmg,
            player_hits: 20,
            total_damage: dmg,
            dpav100: dmg,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        };
        let win_fast = make(true, 95.0, 500_000.0);
        let win_slow = make(true, 120.0, 600_000.0);
        let timeout_hi = make(false, 150.0, 900_000.0);
        let timeout_lo = make(false, 150.0, 400_000.0);

        let mut list = vec![timeout_lo, win_slow, timeout_hi, win_fast];
        list.sort_by(compare_rollouts_desc);
        assert!(list[0].victory && (list[0].final_av - 95.0).abs() < 1e-6);
        assert!(list[1].victory && (list[1].final_av - 120.0).abs() < 1e-6);
        assert!(!list[2].victory && (list[2].player_damage - 900_000.0).abs() < 1e-6);
        assert!(!list[3].victory && (list[3].player_damage - 400_000.0).abs() < 1e-6);

        // Sub-1e-3 AV floating-point noise must not override higher damage or earlier wave clear.
        let mut noisy_low_dmg = make(true, 140.0600, 38_000_000.0);
        noisy_low_dmg.wave_clear_avs = vec![47.87];
        let mut clean_high_dmg = make(true, 140.0604, 52_000_000.0);
        clean_high_dmg.wave_clear_avs = vec![47.87];
        assert_eq!(
            compare_rollouts_desc(&clean_high_dmg, &noisy_low_dmg),
            Ordering::Less
        );

        let mut faster_w1 = make(true, 140.0604, 40_000_000.0);
        faster_w1.wave_clear_avs = vec![35.50];
        assert_eq!(
            compare_rollouts_desc(&faster_w1, &clean_high_dmg),
            Ordering::Less
        );
    }

    #[test]
    fn test_strict_target_improvement_preserves_primary_on_ties() {
        let make = |victory: bool, final_av: f64, wave: i32, hp_ratio: f64, dmg: f64| RolloutMetrics {
            policies: vec![],
            victory,
            defeat: false,
            final_av,
            final_cycle: 1,
            final_wave: wave,
            wave_clear_avs: vec![100.0],
            remaining_enemy_hp_ratio: hp_ratio,
            total_turns: 10,
            total_actions: 12,
            ult_count: 2,
            player_damage: dmg,
            player_hits: 20,
            total_damage: dmg,
            dpav100: dmg,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        };
        let primary = make(true, 222.45, 1, 0.0, 50_000_000.0);
        // Same-AV higher-damage tie must NOT evict primary.
        let equal_av_hi_dmg = make(true, 222.45, 1, 0.0, 51_440_000.0);
        assert!(!is_strict_target_improvement(&equal_av_hi_dmg, &primary));
        // Tiny sub-0.05 AV difference must NOT evict primary.
        let tiny_av_diff = make(true, 222.41, 1, 0.0, 60_000_000.0);
        assert!(!is_strict_target_improvement(&tiny_av_diff, &primary));
        // Clear AV win (> 0.05 AV faster) MUST promote secondary target.
        let clear_win = make(true, 197.91, 2, 0.0, 48_000_000.0);
        let primary_201 = make(true, 201.07, 2, 0.0, 49_000_000.0);
        assert!(is_strict_target_improvement(&clear_win, &primary_201));
        // Victory always beats timeout.
        let timeout_p = make(false, 280.0, 2, 0.2, 40_000_000.0);
        assert!(is_strict_target_improvement(&primary, &timeout_p));
        // Timeout progress: higher wave or lower HP ratio promotes; damage-only tie does not.
        let timeout_same = make(false, 280.0, 2, 0.2, 45_000_000.0);
        let timeout_better_hp = make(false, 280.0, 2, 0.15, 35_000_000.0);
        let timeout_better_wave = make(false, 280.0, 3, 0.9, 30_000_000.0);
        assert!(!is_strict_target_improvement(&timeout_same, &timeout_p));
        assert!(is_strict_target_improvement(&timeout_better_hp, &timeout_p));
        assert!(is_strict_target_improvement(&timeout_better_wave, &timeout_p));
    }

    #[test]
    fn test_build_compact_coupled_probe_grid_dedupes_and_bounds() {
        let pol = |id: usize| vec![("A".to_string(), format!("P{id}"))];
        let mk = |id: usize| RolloutMetrics {
            policies: pol(id),
            victory: true,
            defeat: false,
            final_av: 100.0 + id as f64,
            final_cycle: 0,
            final_wave: 1,
            wave_clear_avs: vec![],
            remaining_enemy_hp_ratio: 0.0,
            total_turns: 1,
            total_actions: 1,
            ult_count: 1,
            player_damage: 1.0,
            player_hits: 1,
            total_damage: 1.0,
            dpav100: 1.0,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        };
        let heuristic_grid: Vec<Vec<(String, String)>> = (0..64).map(pol).collect();
        // First 8 overlap with top-32 heuristic grid, next 8 are outside.
        let ranked_entries: Vec<(RolloutMetrics, Vec<(String, String)>)> = (24..50)
            .map(|i| (mk(i), Vec::new()))
            .collect();
        let compact = build_compact_coupled_probe_grid(&heuristic_grid, &ranked_entries, 32, 16);
        assert_eq!(compact.len(), 40);
        assert!(compact.len() <= 48);
        assert_eq!(compact[0], pol(0));
        assert_eq!(compact[31], pol(31));
        assert_eq!(compact[32], pol(32));
        assert_eq!(compact[39], pol(39));
    }

    #[test]
    fn test_parse_freerun_args_unifies_auto_search_beam() {
        let a = parse_freerun_args(&["--auto".to_string()]).expect("parse --auto");
        assert!(a.auto);
        let b = parse_freerun_args(&["--beam".to_string()]).expect("parse --beam");
        assert!(b.auto);
        let s = parse_freerun_args(&["--search".to_string()]).expect("parse --search");
        assert!(s.auto);
        let d = parse_freerun_args(&[]).expect("parse default");
        assert!(!d.auto);
    }

    #[test]
    fn test_select_opening_shortlist_keeps_baseline_best_and_near_tie() {
        let mk = |victory: bool, defeat: bool, av: f64, dmg: f64| RolloutMetrics {
            policies: vec![],
            victory,
            defeat,
            final_av: av,
            final_cycle: 2,
            final_wave: 2,
            wave_clear_avs: vec![],
            remaining_enemy_hp_ratio: if victory { 0.0 } else { 0.2 },
            total_turns: 20,
            total_actions: 20,
            ult_count: 6,
            player_damage: dmg,
            player_hits: 50,
            total_damage: dmg,
            dpav100: dmg,
            by_actor_damage: BTreeMap::new(),
            elapsed_ms: 1.0,
        };

        // idx 0: baseline (278.77 AV, 32.99M)
        // idx 1: best alternate (278.00 AV, 33.10M)
        // idx 2: near-tied tech-OFF variant (278.77 AV, 32.93M, within 1.5 AV & 2% dmg)
        // idx 3: slower distant variant (295.00 AV, 25.00M)
        let cands = vec![
            mk(true, false, 278.77, 32_991_615.0),
            mk(true, false, 278.00, 33_100_000.0),
            mk(true, false, 278.77, 32_930_612.0),
            mk(true, false, 295.00, 25_000_000.0),
        ];
        assert_eq!(select_opening_shortlist(&cands, 3), vec![0, 1, 2]);

        // Even when baseline is much worse than best alternate, it is always retained.
        let cands2 = vec![
            mk(false, false, 427.46, 59_000_000.0),
            mk(true, false, 337.53, 78_000_000.0),
            mk(true, false, 350.00, 70_000_000.0),
        ];
        assert_eq!(select_opening_shortlist(&cands2, 3), vec![0, 1]);

        // Order-insensitive diff check.
        let base = BattleSetupSpec {
            technique_users: vec!["A".to_string(), "B".to_string()],
            extra_maze_buff_ids: vec![10, 20, 30],
            team_leader: Some("A".to_string()),
            ..Default::default()
        };
        let reordered = BattleSetupSpec {
            technique_users: vec!["B".to_string(), "A".to_string()],
            extra_maze_buff_ids: vec![30, 10, 20],
            team_leader: Some("A".to_string()),
            ..Default::default()
        };
        assert!(compute_opening_diffs(&base, &reordered).is_empty());
        assert_eq!(canonical_opening_key(&base), canonical_opening_key(&reordered));
    }
}
