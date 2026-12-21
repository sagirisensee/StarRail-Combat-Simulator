//! Pillar B: Goal-driven reverse build & upgrade planner (`hsr goal`).
//!
//! Given a target clear threshold (e.g. `--target-cycle 0` / `--target-av 150.0`),
//! runs a 4-tier minimum-cost ladder on top of the pure-Rust combat simulator:
//!   - Tier 0 (0 gold): Current build + full rotation/target/Beam optimization
//!   - Tier 1 (0 gold): Speed breakpoint sweep & substat / ER-rope marginal tweaks
//!   - Tier 2 (0 gold): High-impact relic set swaps (Eagle 4pc `110`, Vonwacq 2pc `308`)
//!   - Tier 3 (0~1 gold): Light Cone swaps (Dance! Dance! Dance! `21018` S5 for Harmony) & superimposition
//!   - Tier 4 (+1 gold): Next Eidolon (`E+1`) cost-effectiveness ladder

use crate::beam::{
    beam_search_ult_timing, refine_ally_targets, sweep_enemy_target_policy,
    sweep_joint_ally_targets, BeamConfig,
};
use crate::freerun::{collect_metrics, compare_rollouts_desc, RolloutMetrics};
use hsr_data::{AbilityIndex, GameDataLoader};
use hsr_kernel::builder::{build_battle, BattleSetupSpec, PreBattlePanelStats, TeamMemberSetup};
use hsr_kernel::damage::CritMode;
use hsr_reconcile::{build_freerun_spec_from_v2_log, find_golden_case, resolve_case_path};
use rustc_hash::FxHashMap;
use serde_json::json;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug)]
pub struct GoalArgs {
    pub from_log: Option<String>,
    pub config: Option<PathBuf>,
    pub target_av: f64,
    pub max_av: f64,
    pub max_turns: usize,
    pub beam_width: usize,
    pub jobs: usize,
    pub force_scan: bool,
    pub json_out: Option<PathBuf>,
}

pub fn parse_goal_args(raw: &[String]) -> Result<GoalArgs, String> {
    let default_jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    let mut out = GoalArgs {
        from_log: None,
        config: None,
        target_av: 150.0,
        max_av: 0.0,
        max_turns: 400,
        beam_width: 4,
        jobs: default_jobs,
        force_scan: false,
        json_out: None,
    };

    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--from-log" | "--log" => {
                i += 1;
                out.from_log = Some(raw.get(i).ok_or("missing value for --from-log")?.clone());
            }
            "--config" => {
                i += 1;
                out.config = Some(PathBuf::from(
                    raw.get(i).ok_or("missing value for --config")?,
                ));
            }
            "--target-av" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --target-av")?;
                out.target_av = v
                    .parse()
                    .map_err(|_| format!("invalid --target-av: {v}"))?;
            }
            "--target-cycle" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --target-cycle")?;
                let c: u32 = v
                    .parse()
                    .map_err(|_| format!("invalid --target-cycle: {v}"))?;
                out.target_av = 150.0 + (c as f64) * 100.0;
            }
            "--av" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av")?;
                out.max_av = v.parse().map_err(|_| format!("invalid --av: {v}"))?;
            }
            "--max-turns" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --max-turns")?;
                out.max_turns = v
                    .parse()
                    .map_err(|_| format!("invalid --max-turns: {v}"))?;
            }
            "--beam-width" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --beam-width")?;
                out.beam_width = v
                    .parse()
                    .map_err(|_| format!("invalid --beam-width: {v}"))?;
            }
            "--jobs" | "-j" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --jobs")?;
                out.jobs = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --jobs: {v}"))?
                    .max(1);
            }
            "--force-scan" => out.force_scan = true,
            "--json" => {
                i += 1;
                out.json_out = Some(PathBuf::from(
                    raw.get(i).ok_or("missing value for --json")?,
                ));
            }
            "-h" | "--help" => return Err(String::new()),
            arg if !arg.starts_with('-') && out.from_log.is_none() && out.config.is_none() => {
                out.from_log = Some(arg.to_string());
            }
            other => return Err(format!("unknown goal argument: {other}")),
        }
        i += 1;
    }

    if out.from_log.is_none() && out.config.is_none() {
        return Err("hsr goal requires --from-log <case> or --config <path.json>".to_string());
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct CandidateProposal {
    tier: u8,
    tier_label: &'static str,
    cost_gold: u8,
    member: String,
    change_desc: String,
    spec: BattleSetupSpec,
}

#[derive(Debug, Clone)]
struct EvaluatedProposal {
    tier: u8,
    tier_label: &'static str,
    cost_gold: u8,
    member: String,
    change_desc: String,
    victory: bool,
    hit_target: bool,
    final_av: f64,
    av_delta: f64,
    player_damage: f64,
    dmg_delta: f64,
    polished: bool,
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

fn ensure_panel(m: &mut TeamMemberSetup) -> &mut PreBattlePanelStats {
    m.pre_battle_panel
        .get_or_insert_with(PreBattlePanelStats::default)
}

fn mutate_speed(spec: &BattleSetupSpec, idx: usize, delta: f64) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    let panel = m.pre_battle_panel.as_mut()?;
    let cur_spd = panel.get("Speed").unwrap_or(0.0);
    if cur_spd <= 0.0 || cur_spd + delta < 80.0 {
        return None;
    }
    panel.raw.insert("Speed".to_string(), cur_spd + delta);
    *panel.raw.entry("SpeedDelta".to_string()).or_insert(0.0) += delta;
    Some(s)
}

fn mutate_crit_rate(spec: &BattleSetupSpec, idx: usize, delta: f64) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    let panel = m.pre_battle_panel.as_mut()?;
    let cur = panel.get("CriticalChance").unwrap_or(0.05);
    if cur >= 0.995 {
        return None;
    }
    let next = (cur + delta).min(1.0);
    panel.raw.insert("CriticalChance".to_string(), next);
    panel.raw.insert("CriticalChanceBase".to_string(), next);
    Some(s)
}

fn mutate_crit_dmg(spec: &BattleSetupSpec, idx: usize, delta: f64) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    let panel = m.pre_battle_panel.as_mut()?;
    let cur = panel.get("CriticalDamage").unwrap_or(0.5);
    panel.raw.insert("CriticalDamage".to_string(), cur + delta);
    panel
        .raw
        .insert("CriticalDamageBase".to_string(), cur + delta);
    Some(s)
}

fn mutate_atk_pct(spec: &BattleSetupSpec, idx: usize, pct: f64) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    let panel = m.pre_battle_panel.as_mut()?;
    let base_atk = panel
        .get("BaseAttack")
        .or_else(|| panel.get("Attack"))
        .unwrap_or(0.0);
    let cur_atk = panel.get("Attack").unwrap_or(0.0);
    if base_atk <= 0.0 || cur_atk <= 0.0 {
        return None;
    }
    panel
        .raw
        .insert("Attack".to_string(), cur_atk + base_atk * pct);
    *panel
        .raw
        .entry("AttackAddedRatio".to_string())
        .or_insert(0.0) += pct;
    Some(s)
}

fn mutate_err(spec: &BattleSetupSpec, idx: usize, delta: f64) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    let panel = ensure_panel(m);
    let cur = panel
        .get("SPRatio")
        .or_else(|| panel.get("SPRatioBase"))
        .unwrap_or(1.0);
    if cur >= 1.18 {
        return None; // Already wearing ER rope
    }
    panel.raw.insert("SPRatio".to_string(), cur + delta);
    panel.raw.insert("SPRatioBase".to_string(), cur + delta);
    Some(s)
}

fn mutate_relic_set(
    spec: &BattleSetupSpec,
    idx: usize,
    new_set_id: i64,
    pieces: i64,
) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    if m.relic_sets
        .iter()
        .any(|&(sid, cnt)| sid == new_set_id && cnt >= pieces)
    {
        return None;
    }
    let is_planar = new_set_id >= 300;
    m.relic_sets.retain(|&(sid, _)| (sid >= 300) != is_planar);
    if pieces >= 4 {
        m.relic_sets.push((new_set_id, 2));
        m.relic_sets.push((new_set_id, 4));
    } else {
        m.relic_sets.push((new_set_id, pieces));
    }
    Some(s)
}

fn mutate_light_cone(
    spec: &BattleSetupSpec,
    idx: usize,
    lc_id: i64,
    superimposition: i64,
) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    if m.light_cone_id == Some(lc_id) && m.light_cone_superimposition >= superimposition {
        return None;
    }
    m.light_cone_id = Some(lc_id);
    m.light_cone_superimposition = superimposition;
    Some(s)
}

fn mutate_eidolon(spec: &BattleSetupSpec, idx: usize, next_rank: i64) -> Option<BattleSetupSpec> {
    let mut s = spec.clone();
    let m = s.team.get_mut(idx)?;
    if m.eidolon >= next_rank || next_rank > 6 {
        return None;
    }
    m.eidolon = next_rank;
    Some(s)
}

/// Fast evaluation of a mutated `BattleSetupSpec` using baseline policies + target overrides.
fn eval_candidate_fast(
    data_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    spec: &BattleSetupSpec,
    policies: &[(String, String)],
    ally_targets: &FxHashMap<String, String>,
    enemy_aim: Option<&str>,
    max_av: f64,
    max_turns: usize,
) -> Result<RolloutMetrics, String> {
    let mut loader = GameDataLoader::with_ability_index(data_root, Arc::clone(ability_index));
    let mut sim = build_battle(&mut loader, spec)?;
    for (name, pol) in policies {
        if let Some(e) = sim.world.get_entity_mut(name) {
            e.policy = pol.clone();
            e.policy_index = 0;
        }
    }
    for (sup, ally) in ally_targets {
        if let Some(e) = sim.world.get_entity_mut(sup) {
            e.default_ally_target = Some(ally.clone());
        }
    }
    if let Some(aim) = enemy_aim {
        for e in &mut sim.world.entities {
            if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                e.enemy_target_policy = Some(aim.to_string());
            }
        }
    }
    let t0 = Instant::now();
    let summary = sim.run_until_av(max_av, max_turns)?;
    Ok(collect_metrics(
        &sim,
        &summary,
        policies.to_vec(),
        t0.elapsed().as_secs_f64() * 1000.0,
    ))
}

/// Full polish (ally target sweep + enemy aim sweep + Beam Ult Polish + ally target refine)
/// on a promising mutated spec.
fn eval_candidate_polished(
    data_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    spec: &BattleSetupSpec,
    policies: &[(String, String)],
    ally_targets: &FxHashMap<String, String>,
    enemy_aim: Option<&str>,
    cfg: &BeamConfig,
) -> Result<RolloutMetrics, String> {
    let mut loader = GameDataLoader::with_ability_index(data_root, Arc::clone(ability_index));
    let mut base = build_battle(&mut loader, spec)?;
    for (sup, ally) in ally_targets {
        if let Some(e) = base.world.get_entity_mut(sup) {
            e.default_ally_target = Some(ally.clone());
        }
    }
    if let Some(aim) = enemy_aim {
        for e in &mut base.world.entities {
            if !e.is_enemy && !e.is_countdown && !e.is_battle_event {
                e.enemy_target_policy = Some(aim.to_string());
            }
        }
    }
    let bres = beam_search_ult_timing(&base, policies.to_vec(), cfg)?;
    let tres = refine_ally_targets(
        &base,
        policies,
        &bres.best_decisions,
        (bres.best_metrics, bres.best_summary, bres.best_sim),
        cfg,
    )?;
    Ok(tres.best_metrics)
}

pub fn run_goal_planner(repo_root: &Path, args: &GoalArgs) -> i32 {
    let t_total = Instant::now();
    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let ability_index = match AbilityIndex::load_from_root(&data_root) {
        Ok(idx) => Arc::new(idx),
        Err(e) => {
            eprintln!("Failed to load AbilityIndex: {e}");
            return 1;
        }
    };
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(&ability_index));

    let (mut spec, label, log_av) = if let Some(ref cfg_path) = args.config {
        let raw = match std::fs::read_to_string(cfg_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Failed to read config {}: {e}", cfg_path.display());
                return 1;
            }
        };
        let sp: BattleSetupSpec = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Failed to parse BattleSetupSpec JSON: {e}");
                return 1;
            }
        };
        let lbl = cfg_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("config")
            .to_string();
        (sp, lbl, 0.0)
    } else {
        let q = args.from_log.as_deref().unwrap_or("");
        let log_path = resolve_log_target(repo_root, q);
        match build_freerun_spec_from_v2_log(&mut loader, &log_path) {
            Ok((sp, lav)) => {
                let lbl = log_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("log")
                    .to_string();
                (sp, lbl, lav)
            }
            Err(e) => {
                eprintln!("Failed to build spec from log: {e}");
                return 1;
            }
        }
    };
    spec.crit_mode = Some(CritMode::Expected);
    spec.auto_ult = true;

    let max_av = if args.max_av > 0.0 {
        args.max_av
    } else if log_av > 0.0 {
        (log_av + 80.0).max(args.target_av + 60.0)
    } else {
        (args.target_av + 120.0).max(300.0)
    };

    // Build baseline simulator to detect paths and run Tier 0 optimization.
    let base_sim = match build_battle(&mut loader, &spec) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to build baseline battle: {e}");
            return 1;
        }
    };

    let mut avatar_paths: FxHashMap<String, String> = FxHashMap::default();
    let mut team_names: Vec<String> = Vec::new();
    for m in &spec.team {
        let name = if !m.name.is_empty() {
            m.name.clone()
        } else {
            m.avatar_id.to_string()
        };
        if let Some(ent) = base_sim.world.get_entity(&name) {
            avatar_paths.insert(name.clone(), ent.path.clone());
        }
        team_names.push(name);
    }

    println!(
        "Goal Planner [{label}] stage={} target_av<={:.2} max_av={:.1} team=[{}]",
        spec.stage_id,
        args.target_av,
        max_av,
        team_names.join(", ")
    );

    // Tier 0: Baseline search (fast 3-token policy grid: E, EA, A -> 3^4=81 combos + target sweep + Beam).
    let base_policies: Vec<(String, String)> =
        team_names.iter().map(|n| (n.clone(), "E".to_string())).collect();
    let t0_base = Instant::now();
    let mut sim0 = base_sim.clone();
    let sum0 = match sim0.run_until_av(max_av, args.max_turns) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Baseline rollout failed: {e}");
            return 1;
        }
    };
    let mut best_m = collect_metrics(
        &sim0,
        &sum0,
        base_policies.clone(),
        t0_base.elapsed().as_secs_f64() * 1000.0,
    );

    let grid = crate::freerun::generate_policy_grid(
        &team_names,
        &["E".to_string(), "EA".to_string(), "A".to_string()],
        &std::collections::BTreeMap::new(),
    );
    let work_q: Mutex<Vec<Vec<(String, String)>>> = Mutex::new(grid);
    let grid_res: Mutex<Vec<RolloutMetrics>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..args.jobs.min(8) {
            let work_q = &work_q;
            let grid_res = &grid_res;
            let wbase = base_sim.clone();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    let Some(pols) = ({ work_q.lock().unwrap().pop() }) else {
                        break;
                    };
                    let mut csim = wbase.clone();
                    for (n, p) in &pols {
                        if let Some(e) = csim.world.get_entity_mut(n) {
                            e.policy = p.clone();
                            e.policy_index = 0;
                        }
                    }
                    let ts = Instant::now();
                    if let Ok(sum) = csim.run_until_av(max_av, args.max_turns) {
                        let m = collect_metrics(&csim, &sum, pols, ts.elapsed().as_secs_f64() * 1000.0);
                        grid_res.lock().unwrap().push(m);
                    }
                })
                .expect("spawn tier0 worker");
        }
    });
    let mut ranked = grid_res.into_inner().unwrap();
    ranked.sort_by(compare_rollouts_desc);
    if let Some(top) = ranked.into_iter().next() {
        if compare_rollouts_desc(&top, &best_m) == Ordering::Less {
            best_m = top;
        }
    }

    let goal_priors = crate::beam::SolverPriors::from_setup(&spec);
    let goal_profile = std::sync::Arc::new(crate::solver::detect_profiles_with_priors(
        &base_sim,
        Some(&goal_priors),
    ));
    let beam_cfg = BeamConfig {
        beam_width: args.beam_width,
        max_windows: 20,
        av_budget: max_av,
        max_turns: args.max_turns,
        workers: args.jobs,
        priors: goal_priors,
        profile: goal_profile.clone(),
    };

    let mut best_ally_targets: FxHashMap<String, String> = FxHashMap::default();
    let mut best_enemy_aim: Option<String> = None;
    let mut targeted_base = base_sim.clone();

    if let Ok(js) = sweep_joint_ally_targets(&targeted_base, &best_m.policies, &best_m, &beam_cfg) {
        if !js.best_targets.is_empty() {
            for (k, v) in &js.best_targets {
                if let Some(e) = targeted_base.world.get_entity_mut(k) {
                    e.default_ally_target = Some(v.clone());
                }
            }
            best_ally_targets = js.best_targets;
            best_m = js.best_metrics;
        }
    }
    if let Ok(es) = sweep_enemy_target_policy(&targeted_base, &best_m.policies, &best_m, &beam_cfg)
    {
        if es.has_changes() {
            crate::beam::apply_enemy_target_sweep(&mut targeted_base, &es);
            best_enemy_aim = es.best_policy.clone();
            best_m = es.best_metrics;
        }
    }
    if let Ok(bres) = beam_search_ult_timing(&targeted_base, best_m.policies.clone(), &beam_cfg) {
        if let Ok(tres) = refine_ally_targets(
            &targeted_base,
            &best_m.policies,
            &bres.best_decisions,
            (bres.best_metrics, bres.best_summary, bres.best_sim),
            &beam_cfg,
        ) {
            for ch in &tres.changes {
                if ch.scope == "全局单体目标" {
                    best_ally_targets.insert(ch.actor.clone(), ch.target.clone());
                }
            }
            best_m = tres.best_metrics;
        }
    }

    let baseline_hit = best_m.victory && best_m.final_av <= args.target_av + 1e-4;
    println!(
        "  Tier 0 (当前配置+排轴): [{}] av={:.2} (目标<={:.2}) dmg={:.0} c{} w{}",
        if baseline_hit {
            "已达标"
        } else if best_m.victory {
            "通关未达标"
        } else {
            "未通关"
        },
        best_m.final_av,
        args.target_av,
        best_m.player_damage,
        best_m.final_cycle,
        best_m.final_wave
    );

    if baseline_hit && !args.force_scan {
        println!(
            "  => 无需改动面板/光锥/星魂！当前配装仅靠优化排轴即可在 {:.2} AV 达成目标 (耗时 {:.1}s)。",
            best_m.final_av,
            t_total.elapsed().as_secs_f64()
        );
        return 0;
    }

    // Build all candidate mutations across Tiers 1–4.
    let mut proposals: Vec<CandidateProposal> = Vec::new();
    for (idx, m) in spec.team.iter().enumerate() {
        let mname = &team_names[idx];
        let path = avatar_paths.get(mname).map(String::as_str).unwrap_or("");

        // Tier 1a: Speed breakpoint sweep (0 gold)
        for &d_spd in &[-6.0, -3.0, 3.0, 6.0, 9.0, 12.0] {
            if let Some(sp) = mutate_speed(&spec, idx, d_spd) {
                proposals.push(CandidateProposal {
                    tier: 1,
                    tier_label: "T1 速线微调",
                    cost_gold: 0,
                    member: mname.clone(),
                    change_desc: format!("速度 {:+.0}", d_spd),
                    spec: sp,
                });
            }
        }
        // Tier 1b: Substat / ER rope tweaks (0 gold)
        if let Some(sp) = mutate_crit_rate(&spec, idx, 0.058) {
            proposals.push(CandidateProposal {
                tier: 1,
                tier_label: "T1 词条微调",
                cost_gold: 0,
                member: mname.clone(),
                change_desc: "暴击 +5.8% (+2词条)".to_string(),
                spec: sp,
            });
        }
        if let Some(sp) = mutate_crit_dmg(&spec, idx, 0.116) {
            proposals.push(CandidateProposal {
                tier: 1,
                tier_label: "T1 词条微调",
                cost_gold: 0,
                member: mname.clone(),
                change_desc: "暴伤 +11.6% (+2词条)".to_string(),
                spec: sp,
            });
        }
        if let Some(sp) = mutate_atk_pct(&spec, idx, 0.078) {
            proposals.push(CandidateProposal {
                tier: 1,
                tier_label: "T1 词条微调",
                cost_gold: 0,
                member: mname.clone(),
                change_desc: "攻击 +7.8% (+2词条)".to_string(),
                spec: sp,
            });
        }
        if let Some(sp) = mutate_err(&spec, idx, 0.1944) {
            proposals.push(CandidateProposal {
                tier: 1,
                tier_label: "T1 换充能绳",
                cost_gold: 0,
                member: mname.clone(),
                change_desc: "充能效率 +19.4% (充能绳)".to_string(),
                spec: sp,
            });
        }

        // Tier 2: Action-bar relic set swaps (0 gold)
        if let Some(sp) = mutate_relic_set(&spec, idx, 110, 4) {
            proposals.push(CandidateProposal {
                tier: 2,
                tier_label: "T2 换遗器套",
                cost_gold: 0,
                member: mname.clone(),
                change_desc: "换风套4件 (放大拉条25%)".to_string(),
                spec: sp,
            });
        }
        if let Some(sp) = mutate_relic_set(&spec, idx, 308, 2) {
            proposals.push(CandidateProposal {
                tier: 2,
                tier_label: "T2 换遗器套",
                cost_gold: 0,
                member: mname.clone(),
                change_desc: "换翁瓦克2件 (开局拉条40%+5%充能)".to_string(),
                spec: sp,
            });
        }

        // Tier 3: Light cone swaps (DDD S5 for Harmony) & superimposition
        if path == "Harmony" || path == "Shaman" {
            if let Some(sp) = mutate_light_cone(&spec, idx, 21018, 5) {
                proposals.push(CandidateProposal {
                    tier: 3,
                    tier_label: "T3 换光锥",
                    cost_gold: 0,
                    member: mname.clone(),
                    change_desc: "换 舞!舞!舞! 叠5 (放大全队拉条24%)".to_string(),
                    spec: sp,
                });
            }
        }
        if let Some(cur_lc) = m.light_cone_id {
            if m.light_cone_superimposition < 5 {
                let is_4star = cur_lc < 23000;
                let next_s = if is_4star {
                    5
                } else {
                    m.light_cone_superimposition + 1
                };
                if let Some(sp) = mutate_light_cone(&spec, idx, cur_lc, next_s) {
                    proposals.push(CandidateProposal {
                        tier: 3,
                        tier_label: "T3 光锥叠影",
                        cost_gold: if is_4star { 0 } else { 1 },
                        member: mname.clone(),
                        change_desc: format!(
                            "光锥{} S{}->S{}",
                            cur_lc, m.light_cone_superimposition, next_s
                        ),
                        spec: sp,
                    });
                }
            }
        }

        // Tier 4: Next Eidolon (+1 gold)
        if m.eidolon < 6 {
            let next_e = m.eidolon + 1;
            if let Some(sp) = mutate_eidolon(&spec, idx, next_e) {
                proposals.push(CandidateProposal {
                    tier: 4,
                    tier_label: "T4 补星魂",
                    cost_gold: 1,
                    member: mname.clone(),
                    change_desc: format!("星魂 E{}->E{}", m.eidolon, next_e),
                    spec: sp,
                });
            }
        }
    }

    println!(
        "  Scanning {} upgrade/tuning candidates across Tiers 1-4 ({} threads)...",
        proposals.len(),
        args.jobs
    );

    // Parallel fast screening of all candidates.
    let prop_q: Mutex<Vec<(usize, CandidateProposal)>> = Mutex::new(
        proposals
            .iter()
            .cloned()
            .enumerate()
            .rev()
            .collect(),
    );
    let fast_results: Mutex<Vec<(usize, RolloutMetrics)>> = Mutex::new(Vec::new());
    let base_pols_ref = &best_m.policies;
    let base_ally_ref = &best_ally_targets;
    let base_aim_ref = best_enemy_aim.as_deref();

    std::thread::scope(|s| {
        for _ in 0..args.jobs {
            let prop_q = &prop_q;
            let fast_results = &fast_results;
            let data_root_ref = &data_root;
            let idx_ref = &ability_index;
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    let Some((i, prop)) = ({ prop_q.lock().unwrap().pop() }) else {
                        break;
                    };
                    if let Ok(m) = eval_candidate_fast(
                        data_root_ref,
                        idx_ref,
                        &prop.spec,
                        base_pols_ref,
                        base_ally_ref,
                        base_aim_ref,
                        max_av,
                        args.max_turns,
                    ) {
                        fast_results.lock().unwrap().push((i, m));
                    }
                })
                .expect("spawn goal screening worker");
        }
    });

    let mut screened = fast_results.into_inner().unwrap();
    screened.sort_by(|a, b| compare_rollouts_desc(&a.1, &b.1));

    // Polish up to 5 zero-gold candidates + up to 4 +1-gold (eidolon/LC) candidates separately
    // so speed tweaks never starve eidolon/light-cone polishing.
    let polish_cfg = BeamConfig {
        beam_width: args.beam_width.min(4),
        max_windows: 16,
        av_budget: max_av,
        max_turns: args.max_turns,
        workers: args.jobs,
        priors: crate::beam::SolverPriors::default(),
        profile: goal_profile,
    };

    let mut evaluated: Vec<EvaluatedProposal> = Vec::new();
    let mut polished_free = 0usize;
    let mut polished_paid = 0usize;
    for (idx, fast_m) in screened {
        let prop = &proposals[idx];
        let improved_fast = compare_rollouts_desc(&fast_m, &best_m) == Ordering::Less
            || (fast_m.victory && fast_m.final_av < best_m.final_av - 0.1);

        let want_polish = if prop.cost_gold == 0 {
            improved_fast && polished_free < 5
        } else {
            (improved_fast || prop.tier == 4) && polished_paid < 4
        };

        let (final_m, did_polish) = if want_polish {
            if prop.cost_gold == 0 {
                polished_free += 1;
            } else {
                polished_paid += 1;
            }
            let mut cand_polish_cfg = polish_cfg.clone();
            cand_polish_cfg.priors = crate::beam::SolverPriors::from_setup(&prop.spec);
            match eval_candidate_polished(
                &data_root,
                &ability_index,
                &prop.spec,
                &best_m.policies,
                &best_ally_targets,
                best_enemy_aim.as_deref(),
                &cand_polish_cfg,
            ) {
                Ok(pm) if compare_rollouts_desc(&pm, &fast_m) == Ordering::Less => (pm, true),
                _ => (fast_m, true),
            }
        } else {
            (fast_m, false)
        };

        let hit = final_m.victory && final_m.final_av <= args.target_av + 1e-4;
        let av_delta = final_m.final_av - best_m.final_av;
        let dmg_delta = final_m.player_damage - best_m.player_damage;
        if hit || av_delta < -0.25 || (!best_m.victory && dmg_delta > best_m.player_damage * 0.02) {
            evaluated.push(EvaluatedProposal {
                tier: prop.tier,
                tier_label: prop.tier_label,
                cost_gold: prop.cost_gold,
                member: prop.member.clone(),
                change_desc: prop.change_desc.clone(),
                victory: final_m.victory,
                hit_target: hit,
                final_av: final_m.final_av,
                av_delta,
                player_damage: final_m.player_damage,
                dmg_delta,
                polished: did_polish,
            });
        }
    }

    // Sort: hit_target desc -> cost_gold asc -> tier asc -> final_av asc -> player_damage desc.
    evaluated.sort_by(|a, b| {
        b.hit_target
            .cmp(&a.hit_target)
            .then_with(|| a.cost_gold.cmp(&b.cost_gold))
            .then_with(|| a.tier.cmp(&b.tier))
            .then_with(|| {
                if a.victory && b.victory {
                    a.final_av
                        .partial_cmp(&b.final_av)
                        .unwrap_or(Ordering::Equal)
                } else {
                    b.victory.cmp(&a.victory)
                }
            })
            .then_with(|| {
                b.player_damage
                    .partial_cmp(&a.player_damage)
                    .unwrap_or(Ordering::Equal)
            })
    });

    println!(
        "\n=== 目标反推推荐方案（基线 av={:.2} -> 目标 <={:.2} AV，耗时 {:.1}s）===",
        best_m.final_av,
        args.target_av,
        t_total.elapsed().as_secs_f64()
    );
    if evaluated.is_empty() {
        println!("  未发现单一微调即可显著压低 AV 的方案（建议放宽目标或组合多项改动）。");
    } else {
        let free_list: Vec<&EvaluatedProposal> =
            evaluated.iter().filter(|e| e.cost_gold == 0).take(8).collect();
        let paid_list: Vec<&EvaluatedProposal> =
            evaluated.iter().filter(|e| e.cost_gold > 0).take(6).collect();
        let mut shown = Vec::new();
        shown.extend(free_list);
        shown.extend(paid_list);
        for (rank, ev) in shown.iter().enumerate() {
            let tag = if ev.hit_target {
                "达标"
            } else if ev.victory {
                "提速"
            } else {
                "提伤"
            };
            println!(
                "  #{:02} [{}|{}金|{}] {} · {:<24} -> av={:6.2} ({:+6.2}) dmg={:10.0} ({:+.0}){}",
                rank + 1,
                tag,
                ev.cost_gold,
                ev.tier_label,
                ev.member,
                ev.change_desc,
                ev.final_av,
                ev.av_delta,
                ev.player_damage,
                ev.dmg_delta,
                if ev.polished { " [Beam]" } else { "" }
            );
        }
    }

    if let Some(ref json_path) = args.json_out {
        let items: Vec<_> = evaluated
            .iter()
            .map(|ev| {
                json!({
                    "tier": ev.tier,
                    "tier_label": ev.tier_label,
                    "cost_gold": ev.cost_gold,
                    "member": ev.member,
                    "change": ev.change_desc,
                    "victory": ev.victory,
                    "hit_target": ev.hit_target,
                    "final_av": ev.final_av,
                    "av_delta": ev.av_delta,
                    "player_damage": ev.player_damage,
                    "dmg_delta": ev.dmg_delta,
                    "polished": ev.polished,
                })
            })
            .collect();
        let payload = json!({
            "source": label,
            "stage_id": spec.stage_id,
            "target_av": args.target_av,
            "baseline": {
                "victory": best_m.victory,
                "final_av": best_m.final_av,
                "final_cycle": best_m.final_cycle,
                "player_damage": best_m.player_damage,
            },
            "elapsed_s": t_total.elapsed().as_secs_f64(),
            "proposals": items,
        });
        if let Err(e) = std::fs::write(
            json_path,
            serde_json::to_string_pretty(&payload).unwrap_or_default(),
        ) {
            eprintln!("Failed to write goal JSON {}: {e}", json_path.display());
            return 1;
        }
        println!("  Saved goal report -> {}", json_path.display());
    }

    0
}
