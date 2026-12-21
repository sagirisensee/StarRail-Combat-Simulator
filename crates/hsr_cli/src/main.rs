//! `hsr` — Pure-Rust Star Rail Combat Simulator & V2 Log Reconciliation CLI.

mod beam;
mod freerun;
mod goal;
mod llm;
mod pack_web_data;
mod query;
mod server;
mod solver;

use hsr_data::{AbilityIndex, GameDataLoader};
use hsr_reconcile::{
    find_golden_case, parse_v2_log, reconcile_case_with_loader, resolve_case_path,
    ReconcileOptions, ReconcileOutcome, GOLDEN_CASES,
};
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn detect_repo_root() -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for anc in cwd.ancestors() {
        if anc.join("data").join("TurnBasedGameData").is_dir() && anc.join("battle_logs").is_dir() {
            return anc.to_path_buf();
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn print_usage() {
    eprintln!(
        "Usage:
  hsr reconcile [--all | <case>] [-v] [--av <val>] [--av-window <w>] [--timeline] [--av-budget <val>] [--no-stop-on-drift] [--av-drift-tol <tol>] [--jobs <n>] [--dump-snapshot <path>]
  hsr triage [--all | <case>] [--jobs <n>]
  hsr inspect <case> [--av <val>] [--av-window <w>]
  hsr freerun [--from-log <case> | --config <path.json>] [--av <val>] [--max-turns <n>] [--crit <expected|always|never>] [--policy <Name=EA,...>] [--no-auto-ult] [--timeline] [--dump-config <path.json>] [--json <out.json>] [--auto] [--budget <sec>] [--optimize-opening] [--optimize-buffs] [--beam-width <w>] [--beam-seeds <k>] [--max-windows <m>] [--policies <E,EA,EAA,A>] [--top <k>] [--jobs <n>]
  hsr goal [--from-log <case> | --config <path.json>] [--target-av <val> | --target-cycle <n>] [--av <val>] [--beam-width <w>] [--force-scan] [--jobs <n>] [--json <out.json>]
  hsr bench [--from-log <case> | --all] [--iters <n>] [--av <val>] [--max-turns <n>] [--jobs <n>]
  hsr serve [--host <127.0.0.1>] [--port <8765>]
  hsr query [<SymbolOrSubstr> [--list] | --hash <int...> | --buff <id> | --equip <id> | --monster <id> | --battle-event <id>]
  hsr pack-web-data [--out <dir>] [--avatars <id,id,...>] [--stages <id,id,...>] [--golden-stages] [--verify]
"
    );
}

#[derive(Default)]
struct CliArgs {
    cmd: String,
    case: Option<String>,
    all: bool,
    verbose: bool,
    timeline: bool,
    no_stop_on_drift: bool,
    av: Option<f64>,
    av_window: f64,
    av_budget: Option<f64>,
    av_drift_tol: f64,
    jobs: Option<usize>,
    dump_snapshot: Option<PathBuf>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut raw: Vec<String> = env::args().skip(1).collect();
    if raw.is_empty() {
        return Err("missing subcommand".to_string());
    }
    let cmd = raw.remove(0);
    if cmd == "-h" || cmd == "--help" {
        return Err(String::new());
    }
    let mut out = CliArgs {
        cmd,
        av_window: 0.05,
        av_drift_tol: 0.015,
        ..Default::default()
    };
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--all" => out.all = true,
            "-v" | "--verbose" => out.verbose = true,
            "--timeline" => out.timeline = true,
            "--no-stop-on-drift" => out.no_stop_on_drift = true,
            "--av" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av")?;
                out.av = Some(v.parse().map_err(|_| format!("invalid --av: {v}"))?);
            }
            "--av-window" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av-window")?;
                out.av_window = v.parse().map_err(|_| format!("invalid --av-window: {v}"))?;
            }
            "--av-budget" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av-budget")?;
                out.av_budget = Some(v.parse().map_err(|_| format!("invalid --av-budget: {v}"))?);
            }
            "--av-drift-tol" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --av-drift-tol")?;
                out.av_drift_tol = v
                    .parse()
                    .map_err(|_| format!("invalid --av-drift-tol: {v}"))?;
            }
            "--jobs" | "-j" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --jobs")?;
                out.jobs = Some(v.parse().map_err(|_| format!("invalid --jobs: {v}"))?);
            }
            "--dump-snapshot" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --dump-snapshot")?;
                out.dump_snapshot = Some(PathBuf::from(v));
            }
            "-h" | "--help" => return Err(String::new()),
            arg if !arg.starts_with('-') && out.case.is_none() => {
                out.case = Some(arg.to_string());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    Ok(out)
}

fn resolve_targets(repo_root: &Path, args: &CliArgs) -> Vec<PathBuf> {
    if args.all {
        return GOLDEN_CASES
            .iter()
            .map(|c| resolve_case_path(repo_root, c))
            .collect();
    }
    if let Some(ref q) = args.case {
        if let Some(c) = find_golden_case(q) {
            return vec![resolve_case_path(repo_root, c)];
        }
        let direct = Path::new(q);
        if direct.is_file() {
            return vec![direct.to_path_buf()];
        }
        return vec![repo_root.join("battle_logs").join(q)];
    }
    vec![resolve_case_path(repo_root, &GOLDEN_CASES[0])]
}

fn print_outcome(
    idx: usize,
    total: usize,
    res: &Result<ReconcileOutcome, String>,
    args: &CliArgs,
    short_name: &str,
) {
    match res {
        Err(e) => {
            println!("[{idx:02}/{total:02}] ERR   {short_name:<26} {e}");
        }
        Ok(r) => {
            let ok = r.is_pass();
            let tag = if ok {
                "PASS"
            } else if r.av_drift.is_some() {
                "DRIFT"
            } else {
                "DIFF"
            };
            let unhandled_total: usize = r.report.unhandled_tasks.iter().map(|(_, c)| *c).sum();
            if let Some(ref d) = r.av_drift {
                if !args.no_stop_on_drift {
                    println!(
                        "[{idx:02}/{total:02}] {tag:<5} {short_name:<26} actor={} ({}) turn#{} GT={:.2} RS={:.4} delta={:+.4} (stopped early) sim={:.1}ms",
                        d.actor, d.kind, d.turn_idx, d.gt_av, d.rs_av, d.delta_av, r.sim_ms
                    );
                    if !args.all || args.verbose {
                        for (dl_av, dl_tid, _, _, dl_op, dl_cur, dl_rq) in &d.delays {
                            println!("   DELAY av={dl_av:7.4} {dl_tid} op={dl_op} cur={dl_cur} rq={dl_rq:?}");
                        }
                    }
                    return;
                }
            }
            println!(
                "[{idx:02}/{total:02}] {tag:<5} {short_name:<26} tot_err={:.6}% max_turn={:.6}% turns={}/{} ults={}/{} unhandled={}({}) sim={:.1}ms",
                r.report.total_err * 100.0,
                r.report.max_turn_err * 100.0,
                r.report.turns_matched,
                r.report.turns_total,
                r.report.ults_matched,
                r.report.ults_total,
                r.report.unhandled_tasks.len(),
                unhandled_total,
                r.sim_ms
            );
            if args.cmd == "triage" && !ok {
                let r_str = r
                    .triage
                    .ratio_gt_over_sim
                    .map(|rv| format!(" R={rv:.6}"))
                    .unwrap_or_default();
                println!(
                    "   [triage] {:?}{r_str} | {}",
                    r.triage.category, r.triage.hint
                );
            }
            if !r.report.unhandled_tasks.is_empty() && (!args.all || args.verbose) {
                let top_u: Vec<String> = r
                    .report
                    .unhandled_tasks
                    .iter()
                    .take(12)
                    .map(|(k, c)| format!("{k}:{c}"))
                    .collect();
                println!("   [unhandled] {}", top_u.join(", "));
            }
            if (!ok || args.verbose) && !r.diff_rows.is_empty() {
                for &(av_k, gd, sd, err) in r.diff_rows.iter().take(15) {
                    let mark = if err <= 1e-6 { "OK" } else { "!!" };
                    let ratio_s = if sd > 0.0 && gd > 0.0 && err > 1e-6 {
                        format!(" R={:.6}", gd / sd)
                    } else {
                        String::new()
                    };
                    println!(
                        "   {mark} av={av_k:7.2}  GT={gd:12.2}  RS={sd:12.2}  err={:.6}%{ratio_s}",
                        err * 100.0
                    );
                }
                if r.diff_rows.len() > 15 {
                    println!("   ... ({} more rows)", r.diff_rows.len() - 15);
                }
            }
            if let Some(iav) = args.av {
                let gt_sum: f64 = r.inspect.gt_hits.iter().map(|h| h.5).sum();
                let rs_sum: f64 = r.inspect.rs_hits.iter().map(|h| h.final_dmg).sum();
                let ratio = if rs_sum > 0.0 {
                    gt_sum / rs_sum
                } else {
                    f64::NAN
                };
                println!(
                    "   === AV {iav:.2} (+/-{:.2}) DIAG: GT={gt_sum:.2} ({} hits) vs RS={rs_sum:.2} ({} hits)  R=GT/RS={ratio:.6} ===",
                    args.av_window,
                    r.inspect.gt_hits.len(),
                    r.inspect.rs_hits.len()
                );
                for (db_av, db_own, db_mod, db_cas) in &r.inspect.debuffs {
                    println!("     DEBUFF av={db_av:.2} owner={db_own} mod={db_mod} caster={db_cas}");
                }
                for (i, h) in r.inspect.gt_hits.iter().enumerate() {
                    println!(
                        "     GT[{i:02}] av={:.2} {} -> {} [{}] crit={} dmg={:.2}",
                        h.0, h.1, h.2, h.3, h.4 as i32, h.5
                    );
                }
                for (i, h) in r.inspect.rs_hits.iter().enumerate() {
                    println!(
                        "     RS[{i:02}] av={:.2} {} -> {} [{}/{}] dmg={:.2} | base={:.2} boost={:.4} def={:.4} res={:.4} vuln={:.4} red={:.4} brk={:.2} crit={:.4}({})",
                        h.av, h.actor, h.target, h.ability, h.skill_type, h.final_dmg,
                        h.base, h.dmg_boost, h.def_mult, h.res_mult, h.vuln_mult,
                        h.dmg_red, h.broken, h.crit, h.is_crit as i32
                    );
                }
            }
        }
    }
}

fn run_reconcile(repo_root: &Path, args: &CliArgs) -> i32 {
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

    let targets = resolve_targets(repo_root, args);
    let n_targets = targets.len();
    let opts = ReconcileOptions {
        verbose: args.verbose,
        max_steps: 1600,
        av_budget_override: args.av_budget,
        inspect_av: args.av,
        av_window: args.av_window,
        show_timeline: args.timeline,
        stop_on_av_drift: !args.no_stop_on_drift,
        av_drift_tol: args.av_drift_tol,
        dump_snapshot: args.dump_snapshot.clone(),
    };

    let n_jobs = args
        .jobs
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .min(n_targets.max(1))
        .max(1);

    let results: Vec<(usize, String, Result<ReconcileOutcome, String>)> = if n_jobs == 1 || n_targets == 1 {
        let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(&ability_index));
        targets
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let short = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                let r = reconcile_case_with_loader(&mut loader, path, &opts);
                (i, short, r)
            })
            .collect()
    } else {
        let next_idx = Mutex::new(0usize);
        let collected = Mutex::new(Vec::with_capacity(n_targets));
        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let next_idx = &next_idx;
                let collected = &collected;
                let targets = &targets;
                let opts = &opts;
                let data_root = &data_root;
                let ability_index = Arc::clone(&ability_index);
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || {
                    let mut loader = GameDataLoader::with_ability_index(data_root, ability_index);
                    loop {
                        let idx = {
                            let mut g = next_idx.lock().unwrap();
                            if *g >= targets.len() {
                                break;
                            }
                            let cur = *g;
                            *g += 1;
                            cur
                        };
                        let path = &targets[idx];
                        let short = path
                            .file_stem()
                            .and_then(|st| st.to_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let res = reconcile_case_with_loader(&mut loader, path, opts);
                        collected.lock().unwrap().push((idx, short, res));
                    }
                    })
                    .expect("spawn reconcile worker thread");
            }
        });
        let mut out = collected.into_inner().unwrap();
        out.sort_by_key(|(idx, _, _)| *idx);
        out
    };

    let mut passed = 0usize;
    let mut unhandled_all: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, short, res) in &results {
        print_outcome(*idx + 1, n_targets, res, args, short);
        if let Ok(r) = res {
            if r.is_pass() {
                passed += 1;
            }
            for (k, c) in &r.report.unhandled_tasks {
                *unhandled_all.entry(k.clone()).or_insert(0) += *c;
            }
        }
    }

    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    println!(
        "\nSummary: {passed}/{n_targets} <0.0001% pure-Rust V2 GT reconciliation (index={idx_ms:.1}ms, total={total_ms:.1}ms, jobs={n_jobs})"
    );
    if !unhandled_all.is_empty() {
        let mut sorted: Vec<_> = unhandled_all.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        println!("Unhandled task types across run ({} distinct):", sorted.len());
        for (k, c) in sorted.iter().take(20) {
            println!("   {c:6}  {k}");
        }
    }
    if passed == n_targets {
        0
    } else {
        1
    }
}

fn run_inspect_log(repo_root: &Path, args: &CliArgs) -> i32 {
    let targets = resolve_targets(repo_root, args);
    for path in targets {
        match parse_v2_log(&path) {
            Ok(log) => {
                println!(
                    "Log: {} (stage_id={}, schema=v{}, final_av={:.2}, turns={}, team={})",
                    path.display(),
                    log.meta.stage_id,
                    log.meta.schema_version,
                    log.meta.final_av,
                    log.turns.len(),
                    log.pre_battle_team
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if let Some(iav) = args.av {
                    for t in &log.turns {
                        if (t.av - iav).abs() <= args.av_window {
                            println!(
                                "  Turn av={:.2} owner={} team={} wave={}",
                                t.av, t.owner_name, t.owner_team, t.wave
                            );
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("Failed to parse {}: {e}", path.display());
                return 1;
            }
        }
    }
    0
}

fn main() {
    let raw_all: Vec<String> = env::args().skip(1).collect();
    let repo_root = detect_repo_root();
    if let Some(first) = raw_all.first().map(String::as_str) {
        match first {
            "freerun" => match freerun::parse_freerun_args(&raw_all[1..]) {
                Ok(fa) => std::process::exit(freerun::run_freerun(&repo_root, &fa)),
                Err(msg) => {
                    if !msg.is_empty() {
                        eprintln!("Error: {msg}");
                    }
                    print_usage();
                    std::process::exit(if msg.is_empty() { 0 } else { 2 });
                }
            },
            "bench" => match freerun::parse_bench_args(&raw_all[1..]) {
                Ok(ba) => std::process::exit(freerun::run_bench(&repo_root, &ba)),
                Err(msg) => {
                    if !msg.is_empty() {
                        eprintln!("Error: {msg}");
                    }
                    print_usage();
                    std::process::exit(if msg.is_empty() { 0 } else { 2 });
                }
            },
            "goal" => match goal::parse_goal_args(&raw_all[1..]) {
                Ok(ga) => std::process::exit(goal::run_goal_planner(&repo_root, &ga)),
                Err(msg) => {
                    if !msg.is_empty() {
                        eprintln!("Error: {msg}");
                    }
                    print_usage();
                    std::process::exit(if msg.is_empty() { 0 } else { 2 });
                }
            },
            "serve" => match server::parse_serve_args(&raw_all[1..]) {
                Ok(sa) => std::process::exit(server::run_serve(&repo_root, &sa)),
                Err(msg) => {
                    if !msg.is_empty() {
                        eprintln!("Error: {msg}");
                    }
                    print_usage();
                    std::process::exit(if msg.is_empty() { 0 } else { 2 });
                }
            },
            "query" => std::process::exit(query::run_query(&repo_root, &raw_all[1..])),
            "pack-web-data" => match pack_web_data::parse_pack_web_data_args(&raw_all[1..]) {
                Ok(pa) => std::process::exit(pack_web_data::run_pack_web_data(&repo_root, &pa)),
                Err(msg) => {
                    if !msg.is_empty() {
                        eprintln!("Error: {msg}");
                    }
                    print_usage();
                    std::process::exit(if msg.is_empty() { 0 } else { 2 });
                }
            },
            _ => {}
        }
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("Error: {msg}");
            }
            print_usage();
            std::process::exit(if msg.is_empty() { 0 } else { 2 });
        }
    };
    let code = match args.cmd.as_str() {
        "reconcile" | "triage" => run_reconcile(&repo_root, &args),
        "inspect" => run_inspect_log(&repo_root, &args),
        other => {
            eprintln!("Unknown subcommand: {other}");
            print_usage();
            2
        }
    };
    std::process::exit(code);
}
