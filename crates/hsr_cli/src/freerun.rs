//! Pure-Rust free-run battle simulator, parallel rotation policy search, and throughput benchmark.

use hsr_data::{AbilityIndex, GameDataLoader};
use hsr_kernel::builder::{build_battle, BattleSetupSpec};
use hsr_kernel::damage::CritMode;
use hsr_kernel::simulator::TurnSimulator;
use hsr_reconcile::{
    build_freerun_spec_from_v2_log, find_golden_case, resolve_case_path, GOLDEN_CASES,
};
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

fn resolve_log_target(repo_root: &Path, query: &str) -> PathBuf {
    if let Some(c) = find_golden_case(query) {
        return resolve_case_path(repo_root, c);
    }
    let direct = Path::new(query);
    if direct.is_file() {
        return direct.to_path_buf();
    }
    repo_root.join("battle_logs").join(query)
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

/// Floating-point AV tolerance (0.001 AV) so sub-millisecond AV noise never overrides
/// earlier wave clears or higher damage.
pub const AV_TIE_EPS: f64 = 1e-3;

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
            // Deterministic tie-breaker: prefer shorter, more active policies (E > A > EA > EAA)
            // so equal-AV/damage rollouts never depend on worker completion order.
            for ((_, pa), (_, pb)) in a.policies.iter().zip(b.policies.iter()) {
                let ord = pa.len().cmp(&pb.len()).then_with(|| pb.cmp(pa));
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
    let mut non_player: FxHashSet<&str> = FxHashSet::default();
    for e in &sim.world.entities {
        if e.is_enemy || e.is_countdown {
            non_player.insert(e.name.as_str());
        }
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

fn evaluate_cloned_rollout(
    base_sim: &TurnSimulator,
    policies: Vec<(String, String)>,
    max_av: f64,
    max_turns: usize,
) -> Result<(RolloutMetrics, TurnSimulator), String> {
    let t0 = Instant::now();
    let mut sim = base_sim.clone();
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
    pub from_log: Option<String>,
    pub config: Option<PathBuf>,
    pub dump_config: Option<PathBuf>,
    pub av: Option<f64>,
    pub max_turns: usize,
    pub crit: CritMode,
    pub auto_ult: bool,
    pub policy_overrides: Vec<(String, String)>,
    pub timeline: bool,
    pub json_out: Option<PathBuf>,
    pub search: bool,
    pub beam: bool,
    pub beam_width: usize,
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
        from_log: None,
        config: None,
        dump_config: None,
        av: None,
        max_turns: 400,
        crit: CritMode::Expected,
        auto_ult: true,
        policy_overrides: Vec::new(),
        timeline: false,
        json_out: None,
        search: false,
        beam: false,
        beam_width: 6,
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
            "--from-log" | "--log" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --from-log")?;
                out.from_log = Some(v.clone());
            }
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
            "--search" => out.search = true,
            "--beam" => out.beam = true,
            "--beam-width" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --beam-width")?;
                out.beam_width = v
                    .parse()
                    .map_err(|_| format!("invalid --beam-width: {v}"))?;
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
            arg if !arg.starts_with('-') && out.from_log.is_none() && out.config.is_none() => {
                out.from_log = Some(arg.to_string());
            }
            other => return Err(format!("unknown freerun argument: {other}")),
        }
        i += 1;
    }
    Ok(out)
}

fn load_spec_for_freerun(
    repo_root: &Path,
    loader: &mut GameDataLoader,
    args: &FreerunArgs,
) -> Result<(BattleSetupSpec, String, Option<f64>), String> {
    if let Some(ref cfg_path) = args.config {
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
        return Ok((spec, label, None));
    }

    let query = args
        .from_log
        .as_deref()
        .unwrap_or(GOLDEN_CASES[0].log_file);
    let log_path = resolve_log_target(repo_root, query);
    let (mut spec, log_final_av) = build_freerun_spec_from_v2_log(loader, &log_path)?;
    spec.auto_ult = args.auto_ult;
    spec.crit_mode = Some(args.crit);
    spec.defer_opening_drain = false;
    let label = log_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(query)
        .to_string();
    Ok((spec, label, Some(log_final_av)))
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

    if !args.search {
        let policies: Vec<(String, String)> = spec
            .team
            .iter()
            .map(|m| (m.name.clone(), m.policy.clone()))
            .collect();

        if args.beam {
            let workers = args.jobs.unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .clamp(1, 8)
            });
            let cfg = crate::beam::BeamConfig {
                beam_width: args.beam_width,
                max_windows: args.max_windows,
                av_budget: max_av,
                max_turns: args.max_turns,
                workers,
            };
            let res = match crate::beam::beam_search_ult_timing(&base_sim, policies, &cfg) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Beam search failed: {e}");
                    return 1;
                }
            };
            let base = &res.baseline_metrics;
            let best = &res.best_metrics;
            let holds: Vec<String> = res
                .best_decisions
                .iter()
                .filter(|d| d.choice == crate::beam::UltChoice::Hold)
                .map(|d| format!("{}@av={:.1}(w{})", d.actor, d.av, d.wave))
                .collect();
            println!(
                "FreeRun Beam Search [{label}] stage={} width={} windows={} evals={} wall={:.1}ms",
                spec.stage_id,
                cfg.beam_width,
                res.windows_explored,
                res.evaluations,
                res.elapsed_ms
            );
            println!(
                "  Baseline (auto_ult): dmg={:.0} av={:.2} c{} w{} win={}",
                base.player_damage, base.final_av, base.final_cycle, base.final_wave, base.victory
            );
            println!(
                "  Beam Best          : dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) c{} w{} win={}",
                best.player_damage,
                best.player_damage - base.player_damage,
                best.final_av,
                best.final_av - base.final_av,
                best.final_cycle,
                best.final_wave,
                best.victory
            );
            if !holds.is_empty() {
                println!("  Held Ult Windows   : {}", holds.join(", "));
            } else {
                println!("  Held Ult Windows   : (none — immediate auto_ult is already optimal)");
            }
            let actual_parts: Vec<String> = best
                .policies
                .iter()
                .map(|(n, _)| {
                    format!(
                        "{}: {}",
                        n,
                        crate::llm::format_actual_action_sequence(&res.best_sim, n)
                    )
                })
                .collect();
            println!("  Actual Actions     : {}", actual_parts.join(" | "));
            let audit = hsr_kernel::audit::audit_turn_log(&res.best_sim);
            println!(
                "  Legality Audit     : {} (errors={}, warnings={}, notices={})",
                if audit.passed { "PASS" } else { "FAIL" },
                audit.error_count,
                audit.warning_count,
                audit.notice_count
            );
            for iss in &audit.issues {
                println!("    [{:?}/{}] {}", iss.severity, iss.code, iss.message);
            }
            if args.timeline {
                println!("  Timeline ({} actions):", res.best_sim.turn_log.len());
                for ev in &res.best_sim.turn_log {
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
            }
            if let Some(ref json_path) = args.json_out {
                let timeline_json: Vec<Value> = res
                    .best_sim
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
                            "targets": ev.targets,
                        })
                    })
                    .collect();
                let mut payload = json!({
                    "mode": "beam",
                    "source": label,
                    "stage_id": spec.stage_id,
                    "max_av": max_av,
                    "beam_width": cfg.beam_width,
                    "windows_explored": res.windows_explored,
                    "evaluations": res.evaluations,
                    "index_ms": idx_ms,
                    "build_ms": build_ms,
                    "elapsed_ms": res.elapsed_ms,
                    "baseline": metrics_to_json(base),
                    "best": metrics_to_json(best),
                    "holds": holds,
                    "timeline": timeline_json,
                });
                if let Some(obj) = payload.as_object_mut() {
                    if let Ok(audit_val) = serde_json::to_value(&audit) {
                        obj.insert("audit".to_string(), audit_val);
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
            return 0;
        }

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

    // Parallel rotation policy search mode (--search)
    let grid = generate_policy_grid(&team_names, &args.candidate_policies, &pinned);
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

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let next_idx = &next_idx;
            let results = &results;
            let first_err = &first_err;
            let grid = &grid;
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
                        let cur = *g;
                        *g += 1;
                        cur
                    };
                    match evaluate_cloned_rollout(&worker_base, grid[idx].clone(), max_av, args.max_turns) {
                        Ok((m, _)) => results.lock().unwrap().push(m),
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
    let mut ranked = results.into_inner().unwrap();
    ranked.sort_by(compare_rollouts_desc);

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

    if args.beam && !ranked.is_empty() {
        // Select up to `beam_seeds` distinct-outcome seeds from Phase 1 (avoiding identical-AV/damage ties).
        let mut seeds: Vec<&RolloutMetrics> = Vec::new();
        let mut seen_seed_sigs: FxHashSet<(bool, i64, i64)> = FxHashSet::default();
        for cand in &ranked {
            let sig = (
                cand.victory,
                (cand.final_av * 100.0).round() as i64,
                (cand.player_damage / 100.0).round() as i64,
            );
            if seen_seed_sigs.insert(sig) {
                seeds.push(cand);
                if seeds.len() >= args.beam_seeds.max(1) {
                    break;
                }
            }
        }
        if seeds.is_empty() {
            seeds.push(&ranked[0]);
        }

        let cfg = crate::beam::BeamConfig {
            beam_width: args.beam_width,
            max_windows: args.max_windows,
            av_budget: max_av,
            max_turns: args.max_turns,
            workers: n_jobs,
        };

        for (seed_idx, winner) in seeds.iter().enumerate() {
            if seeds.len() > 1 {
                let pol_s: Vec<String> = winner
                    .policies
                    .iter()
                    .map(|(n, p)| format!("{n}={p}"))
                    .collect();
                println!(
                    "  --- Beam Seed {}/{} (av={:.2}, dmg={:.0} | {}) ---",
                    seed_idx + 1,
                    seeds.len(),
                    winner.final_av,
                    winner.player_damage,
                    pol_s.join(" ")
                );
            }
            let mut targeted_base = base_sim.clone();
            let mut pre_beam_winner = (*winner).clone();
            match crate::beam::sweep_joint_ally_targets(
                &targeted_base,
                &winner.policies,
                &pre_beam_winner,
                &cfg,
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
                &cfg,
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
            match crate::beam::beam_search_ult_timing(
                &targeted_base,
                pre_beam_winner.policies.clone(),
                &cfg,
            ) {
                Ok(bres) => {
                    let b_dmg = bres.best_metrics.player_damage;
                    let b_av = bres.best_metrics.final_av;
                    let holds: Vec<String> = bres
                        .best_decisions
                        .iter()
                        .filter(|d| d.choice == crate::beam::UltChoice::Hold)
                        .map(|d| format!("{}@av={:.1}(w{})", d.actor, d.av, d.wave))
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
                        cfg.beam_width,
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

                    let mut final_m = bres.best_metrics;
                    let mut final_sum = bres.best_summary;
                    let mut final_sim = bres.best_sim;

                    match crate::beam::refine_per_action_ea(
                        &targeted_base,
                        &pre_beam_winner.policies,
                        &bres.best_decisions,
                        (final_m.clone(), final_sum.clone(), final_sim.clone()),
                        &cfg,
                        2,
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
                                "  Per-Action E<->A Refine (evals={}, {:.1}ms): dmg={:.0} ({:+.0}) av={:.2} ({:+.2}) win={} | flips=[{}]",
                                rres.evaluations,
                                rres.elapsed_ms,
                                rb.player_damage,
                                rb.player_damage - final_m.player_damage,
                                rb.final_av,
                                rb.final_av - final_m.final_av,
                                rb.victory,
                                flips.join(", ")
                            );
                            final_m = rres.best_metrics;
                            final_sum = rres.best_summary;
                            final_sim = rres.best_sim;
                        }
                        Err(e) => eprintln!("  Per-Action E<->A Refine failed: {e}"),
                    }

                    let mut global_changes: Vec<(String, String)> = Vec::new();
                    match crate::beam::refine_ally_targets(
                        &targeted_base,
                        &pre_beam_winner.policies,
                        &bres.best_decisions,
                        (final_m.clone(), final_sum.clone(), final_sim.clone()),
                        &cfg,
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
                            beam_width: cfg.beam_width.min(4),
                            max_windows: cfg.max_windows.min(20),
                            av_budget: if final_m.victory {
                                (final_m.final_av + 15.0).min(cfg.av_budget)
                            } else {
                                cfg.av_budget
                            },
                            max_turns: cfg.max_turns,
                            workers: cfg.workers,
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
                                        .map(|d| format!("{}@av={:.1}(w{})", d.actor, d.av, d.wave))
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
                    }
                }
                Err(e) => eprintln!("  Beam Ult Polish failed: {e}"),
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
        });
        if let Some((ref m, ref sim)) = refined_best {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("refined".to_string(), metrics_to_json(m));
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
    pub from_log: Option<String>,
    pub all: bool,
    pub iters: usize,
    pub av: f64,
    pub max_turns: usize,
    pub jobs: Option<usize>,
}

pub fn parse_bench_args(raw: &[String]) -> Result<BenchArgs, String> {
    let mut out = BenchArgs {
        from_log: None,
        all: false,
        iters: 32,
        av: 150.0,
        max_turns: 400,
        jobs: None,
    };
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--all" => out.all = true,
            "--from-log" | "--log" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --from-log")?;
                out.from_log = Some(v.clone());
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
            arg if !arg.starts_with('-') && out.from_log.is_none() => {
                out.from_log = Some(arg.to_string());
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

    let targets: Vec<PathBuf> = if args.all {
        GOLDEN_CASES
            .iter()
            .map(|c| resolve_case_path(repo_root, c))
            .collect()
    } else if let Some(ref q) = args.from_log {
        vec![resolve_log_target(repo_root, q)]
    } else {
        vec![resolve_case_path(repo_root, &GOLDEN_CASES[0])]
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

    for (ci, log_path) in targets.iter().enumerate() {
        let short = log_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let (spec, _) = match build_freerun_spec_from_v2_log(&mut loader, log_path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[{:02}/{:02}] ERR  {short:<26} {e}", ci + 1, targets.len());
                return 1;
            }
        };
        let t_build = Instant::now();
        let base_sim = match build_battle(&mut loader, &spec) {
            Ok(sim) => sim,
            Err(e) => {
                eprintln!("[{:02}/{:02}] ERR  {short:<26} {e}", ci + 1, targets.len());
                return 1;
            }
        };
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
                        match evaluate_cloned_rollout(&worker_base, policies.clone(), args.av, args.max_turns) {
                            Ok((m, _)) => {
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
}
