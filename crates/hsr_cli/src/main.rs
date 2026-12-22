//! `hsr` — Pure-Rust Star Rail Combat Simulator & Archetype Auto-Solver CLI.

mod audit_coverage;
mod beam;
mod freerun;
mod goal;
mod llm;
mod pack_web_data;
mod query;
mod server;
mod solver;

use std::env;
use std::path::PathBuf;

fn detect_repo_root() -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for anc in cwd.ancestors() {
        if anc.join("data").join("TurnBasedGameData").is_dir() && anc.join("Cargo.toml").is_file() {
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
  hsr freerun --config <path.json> [--av <val>] [--max-turns <n>] [--crit <expected|always|never>] [--policy <Name=EA,...>] [--no-auto-ult] [--timeline] [--dump-config <path.json>] [--json <out.json>] [--auto] [--budget <sec>] [--optimize-opening] [--optimize-buffs] [--beam-width <w>] [--beam-seeds <k>] [--max-windows <m>] [--policies <E,EA,EAA,A>] [--top <k>] [--jobs <n>]
  hsr goal --config <path.json> [--target-av <val> | --target-cycle <n>] [--av <val>] [--beam-width <w>] [--force-scan] [--jobs <n>] [--json <out.json>]
  hsr bench --config <path.json> [--iters <n>] [--av <val>] [--max-turns <n>] [--jobs <n>]
  hsr serve [--host <127.0.0.1>] [--port <8765>]
  hsr query [<SymbolOrSubstr> [--list] | --hash <int...> | --buff <id> | --equip <id> | --monster <id> | --battle-event <id>]
  hsr audit-coverage [--all] [--top <N>]
  hsr pack-web-data [--out <dir>] [--avatars <id,id,...>] [--stages <id,id,...>] [--verify]
"
    );
}

fn main() {
    let raw_all: Vec<String> = env::args().skip(1).collect();
    let repo_root = detect_repo_root();
    let Some(first) = raw_all.first().map(String::as_str) else {
        print_usage();
        std::process::exit(2);
    };
    match first {
        "-h" | "--help" => {
            print_usage();
            std::process::exit(0);
        }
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
        "audit-coverage" => {
            std::process::exit(audit_coverage::run_audit_coverage(&repo_root, &raw_all[1..]))
        }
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
        other => {
            eprintln!("Unknown subcommand: {other}");
            print_usage();
            std::process::exit(2);
        }
    }
}
