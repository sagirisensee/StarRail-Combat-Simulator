//! `hsr audit-coverage` — Static VM operator coverage report against `AbilityIndex`.

use hsr_data::AbilityIndex;
use hsr_kernel::vm::coverage::{
    is_supported_predicate_type, is_supported_target_type, is_supported_task_type,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::path::Path;
use std::time::Instant;

const DOMAINS: [&str; 6] = [
    "Avatar & Servant",
    "LightCone",
    "Relic",
    "Monster",
    "BattleEvent & Level",
    "GlobalMod & Template",
];

#[derive(Default)]
struct DomainStats {
    symbols: usize,
    task_total: usize,
    task_covered: usize,
    task_types_seen: FxHashSet<String>,
    task_types_covered: FxHashSet<String>,
    pred_total: usize,
    pred_covered: usize,
    pred_types_missing: FxHashSet<String>,
    target_total: usize,
    target_covered: usize,
    target_types_missing: FxHashSet<String>,
}

#[derive(Default)]
struct MissingEntry {
    instances: usize,
    symbols: FxHashSet<String>,
    samples: Vec<String>,
}

impl MissingEntry {
    fn record(&mut self, symbol: &str) {
        self.instances += 1;
        if self.symbols.insert(symbol.to_string()) && self.samples.len() < 3 {
            self.samples.push(symbol.to_string());
        }
    }
}

struct AuditState {
    domains: [DomainStats; 6],
    missing_tasks: FxHashMap<String, MissingEntry>,
    missing_preds: FxHashMap<String, MissingEntry>,
    missing_targets: FxHashMap<String, MissingEntry>,
}

impl Default for AuditState {
    fn default() -> Self {
        Self {
            domains: std::array::from_fn(|_| DomainStats::default()),
            missing_tasks: FxHashMap::default(),
            missing_preds: FxHashMap::default(),
            missing_targets: FxHashMap::default(),
        }
    }
}

#[derive(Clone, Copy)]
enum WalkCtx {
    Neutral,
    Task,
    Predicate,
    Target,
}

fn is_excluded_non_core(rel_path: &str, symbol: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    for pat in [
        "/Activity/",
        "/GridFight/",
        "/Story/",
        "/SpecialAvatar/",
        "/Avatar/Assistant/",
        "TrialPlayerPassiveAbility",
        "BoxingGym",
        "NewBoxingClub",
        "SilverWolfEvent",
        "AetherDivide",
    ] {
        if norm.contains(pat) {
            return true;
        }
    }
    let lp = norm.to_ascii_lowercase();
    let ls = symbol.to_ascii_lowercase();
    for kw in [
        "rogue",
        "gridfight",
        "activity",
        "evolvebuild",
        "heliobus",
        "museum",
        "clockpark",
        "drinkmaker",
        "swordtraining",
        "matchthree",
        "monopoly",
        "marble",
        "starfight",
        "aetherdivide",
        "boxing",
    ] {
        if lp.contains(kw) || ls.contains(kw) {
            return true;
        }
    }
    false
}

fn domain_idx_for(rel_path: &str, fallback_global: bool) -> usize {
    if fallback_global {
        return 5;
    }
    let norm = rel_path.replace('\\', "/");
    if norm.contains("/Avatar/") || norm.contains("/Servant/") {
        0
    } else if norm.contains("/Equip/") || norm.contains("EquipmemtAbility") {
        1
    } else if norm.contains("RelicAbility") {
        2
    } else if norm.contains("/Monster/") {
        3
    } else if norm.contains("/BattleEvent/")
        || norm.contains("BattleEventAbility")
        || norm.contains("/Level/")
        || norm.contains("/ElationBattle/")
        || norm.contains("/FinalityBattle/")
    {
        4
    } else {
        5
    }
}

fn is_task_list_field(key: &str) -> bool {
    matches!(
        key,
        "OnStart"
            | "OnAdd"
            | "OnInsertAbort"
            | "TaskList"
            | "SuccessTaskList"
            | "FailedTaskList"
            | "CallbackConfig"
            | "OnEnterRange"
            | "OnExitRange"
            | "OnValueChange"
            | "OnHit"
            | "HitTaskList"
            | "FinishTaskList"
            | "OnCreate"
            | "OnAbort"
            | "DefaultTaskList"
            | "OnDestroy"
            | "TaskListOnSuccess"
            | "TaskListOnFail"
    )
}

fn is_pred_field(key: &str) -> bool {
    matches!(
        key,
        "Predicate" | "PredicateList" | "Condition" | "FilterPredicate"
    )
}

fn is_target_field(key: &str) -> bool {
    matches!(
        key,
        "TargetType"
            | "ToTargetType"
            | "ParamTarget"
            | "Targets"
            | "SourceTargetType"
            | "CasterTargetType"
    )
}

fn looks_like_presentation(full_type: &str) -> bool {
    let s = full_type
        .strip_prefix("RPG.GameCore.")
        .unwrap_or(full_type)
        .to_ascii_lowercase();
    for kw in [
        "anim", "effect", "audio", "sound", "voice", "sfx", "camera", "ui", "hud", "talk",
        "dialog", "timeline", "vfx", "material", "color", "shader", "mesh", "hide", "show",
        "caption", "banner", "toast", "hint", "bubble", "light", "shake", "blur", "fade", "lookat",
        "ik", "clip", "subtitle", "video", "cg",
    ] {
        if s.contains(kw) {
            return true;
        }
    }
    false
}

fn walk_value(val: &Value, ctx: WalkCtx, dom_idx: usize, symbol: &str, state: &mut AuditState) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                walk_value(item, ctx, dom_idx, symbol, state);
            }
        }
        Value::Object(map) => {
            if let Some(t) = map.get("$type").and_then(Value::as_str) {
                if !t.is_empty() {
                    let short = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
                    let kind = if is_supported_task_type(t) && matches!(ctx, WalkCtx::Task) {
                        WalkCtx::Task
                    } else if short.starts_with("By") {
                        WalkCtx::Predicate
                    } else if short.starts_with("Target") {
                        WalkCtx::Target
                    } else {
                        ctx
                    };
                    match kind {
                        WalkCtx::Task => {
                            let d = &mut state.domains[dom_idx];
                            d.task_total += 1;
                            d.task_types_seen.insert(t.to_string());
                            if is_supported_task_type(t) {
                                d.task_covered += 1;
                                d.task_types_covered.insert(t.to_string());
                            } else {
                                state
                                    .missing_tasks
                                    .entry(t.to_string())
                                    .or_default()
                                    .record(symbol);
                            }
                        }
                        WalkCtx::Predicate => {
                            let d = &mut state.domains[dom_idx];
                            d.pred_total += 1;
                            if is_supported_predicate_type(t) {
                                d.pred_covered += 1;
                            } else {
                                d.pred_types_missing.insert(t.to_string());
                                state
                                    .missing_preds
                                    .entry(t.to_string())
                                    .or_default()
                                    .record(symbol);
                            }
                        }
                        WalkCtx::Target => {
                            let d = &mut state.domains[dom_idx];
                            d.target_total += 1;
                            if is_supported_target_type(t) {
                                d.target_covered += 1;
                            } else {
                                d.target_types_missing.insert(t.to_string());
                                state
                                    .missing_targets
                                    .entry(t.to_string())
                                    .or_default()
                                    .record(symbol);
                            }
                        }
                        WalkCtx::Neutral => {}
                    }
                }
            }
            for (k, v) in map {
                if k == "$type" {
                    continue;
                }
                let next_ctx = if is_task_list_field(k) {
                    WalkCtx::Task
                } else if is_pred_field(k) {
                    WalkCtx::Predicate
                } else if is_target_field(k) {
                    WalkCtx::Target
                } else {
                    match ctx {
                        WalkCtx::Predicate => WalkCtx::Predicate,
                        WalkCtx::Target => WalkCtx::Target,
                        _ => WalkCtx::Neutral,
                    }
                };
                if k == "CaseList" {
                    if let Value::Array(cases) = v {
                        for c in cases {
                            if let Value::Object(cm) = c {
                                for (ck, cv) in cm {
                                    let cctx = if is_task_list_field(ck) {
                                        WalkCtx::Task
                                    } else if is_pred_field(ck) {
                                        WalkCtx::Predicate
                                    } else {
                                        WalkCtx::Neutral
                                    };
                                    walk_value(cv, cctx, dom_idx, symbol, state);
                                }
                            }
                        }
                        continue;
                    }
                }
                walk_value(v, next_ctx, dom_idx, symbol, state);
            }
        }
        _ => {}
    }
}

fn pct(cov: usize, total: usize) -> f64 {
    if total == 0 {
        100.0
    } else {
        (cov as f64 / total as f64) * 100.0
    }
}

pub fn run_audit_coverage(repo_root: &Path, args: &[String]) -> i32 {
    let mut include_all = false;
    let mut top_n: usize = 30;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => include_all = true,
            "--top" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("Error: missing value for --top");
                    return 2;
                };
                match v.parse::<usize>() {
                    Ok(n) => top_n = n,
                    Err(_) => {
                        eprintln!("Error: invalid --top value: {v}");
                        return 2;
                    }
                }
            }
            "-h" | "--help" => {
                eprintln!("Usage: hsr audit-coverage [--all] [--top <N>]");
                return 0;
            }
            other => {
                eprintln!("Error: unknown audit-coverage argument: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let t0 = Instant::now();
    let idx = match AbilityIndex::load_from_root(&data_root) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("Error loading AbilityIndex: {e}");
            return 1;
        }
    };
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut state = AuditState::default();
    let mut excluded = 0usize;

    for (name, val) in &idx.abilities {
        let rel = idx.symbol_sources.get(name).map(String::as_str).unwrap_or("");
        if !include_all && is_excluded_non_core(rel, name) {
            excluded += 1;
            continue;
        }
        let dom = domain_idx_for(rel, false);
        state.domains[dom].symbols += 1;
        walk_value(val, WalkCtx::Neutral, dom, name, &mut state);
    }
    for (name, val) in &idx.global_modifiers {
        let rel = idx.symbol_sources.get(name).map(String::as_str).unwrap_or("");
        if !include_all && is_excluded_non_core(rel, name) {
            excluded += 1;
            continue;
        }
        state.domains[5].symbols += 1;
        walk_value(val, WalkCtx::Neutral, 5, name, &mut state);
    }
    for (name, tasks) in &idx.global_templates {
        let rel = idx.symbol_sources.get(name).map(String::as_str).unwrap_or("");
        if !include_all && is_excluded_non_core(rel, name) {
            excluded += 1;
            continue;
        }
        state.domains[5].symbols += 1;
        for tval in tasks {
            walk_value(tval, WalkCtx::Task, 5, name, &mut state);
        }
    }

    let scope = if include_all {
        "ALL (including Activity / SU / GridFight / Story)"
    } else {
        "CORE COMBAT ONLY (excluding Activity / SU / GridFight / Story / Trial)"
    };
    println!("VM Coverage Audit — {scope}");
    println!(
        "AbilityIndex loaded in {load_ms:.1}ms (files={}, excluded_symbols={excluded})",
        idx.files_scanned
    );
    println!(
        "(Note: AbilityIndex pre-prunes pure presentation nodes in prunable.rs before indexing.)\n"
    );

    println!(
        "{:<22} {:>7} {:>16} {:>14} {:>16} {:>10} {:>16}",
        "Domain", "Symbols", "Task Inst Cov", "Task Types", "Pred Inst Cov", "Pred Miss", "Target Inst Cov"
    );
    let mut tot = DomainStats::default();
    for (i, d) in state.domains.iter().enumerate() {
        tot.symbols += d.symbols;
        tot.task_total += d.task_total;
        tot.task_covered += d.task_covered;
        tot.task_types_seen.extend(d.task_types_seen.iter().cloned());
        tot.task_types_covered
            .extend(d.task_types_covered.iter().cloned());
        tot.pred_total += d.pred_total;
        tot.pred_covered += d.pred_covered;
        tot.pred_types_missing
            .extend(d.pred_types_missing.iter().cloned());
        tot.target_total += d.target_total;
        tot.target_covered += d.target_covered;
        tot.target_types_missing
            .extend(d.target_types_missing.iter().cloned());
        println!(
            "{:<22} {:>7} {:>8}/{:<7} {:>4}/{:<4} ({:4.1}%) {:>7}/{:<7} {:>9} {:>7}/{:<7}",
            DOMAINS[i],
            d.symbols,
            d.task_covered,
            d.task_total,
            d.task_types_covered.len(),
            d.task_types_seen.len(),
            pct(d.task_covered, d.task_total),
            d.pred_covered,
            d.pred_total,
            d.pred_types_missing.len(),
            d.target_covered,
            d.target_total,
        );
    }
    println!(
        "{:<22} {:>7} {:>8}/{:<7} ({:5.2}%)   Pred={:5.2}% (miss {} types)   Target={:5.2}% (miss {} types)",
        "TOTAL",
        tot.symbols,
        tot.task_covered,
        tot.task_total,
        pct(tot.task_covered, tot.task_total),
        pct(tot.pred_covered, tot.pred_total),
        tot.pred_types_missing.len(),
        pct(tot.target_covered, tot.target_total),
        tot.target_types_missing.len(),
    );
    println!(
        "Unique Task types (post-prune): {}/{} ({:.2}%)\n",
        tot.task_types_covered.len(),
        tot.task_types_seen.len(),
        pct(tot.task_types_covered.len(), tot.task_types_seen.len())
    );

    print_missing_section("MISSING TASKS", &state.missing_tasks, top_n, true);
    print_missing_section("MISSING PREDICATES", &state.missing_preds, top_n, false);
    print_missing_section("MISSING TARGET TYPES", &state.missing_targets, top_n, false);
    0
}

fn print_missing_section(
    title: &str,
    map: &FxHashMap<String, MissingEntry>,
    top_n: usize,
    classify_pres: bool,
) {
    let mut rows: Vec<(&String, &MissingEntry)> = map.iter().collect();
    rows.sort_by(|a, b| b.1.instances.cmp(&a.1.instances).then_with(|| a.0.cmp(b.0)));
    println!("=== {title} (unique={}, showing top {}) ===", rows.len(), top_n.min(rows.len()));
    for (name, e) in rows.into_iter().take(top_n) {
        let short = name.strip_prefix("RPG.GameCore.").unwrap_or(name);
        let tag = if classify_pres {
            if looks_like_presentation(name) {
                "[表现/UI?] "
            } else {
                "[机械/待核] "
            }
        } else {
            ""
        };
        println!(
            "  {tag}{short:<48} inst={:<5} syms={:<4} e.g. {}",
            e.instances,
            e.symbols.len(),
            e.samples.join(", ")
        );
    }
    println!();
}
