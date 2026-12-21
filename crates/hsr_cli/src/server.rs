//! Pure-Rust offline-compilable HTTP server (`hsr serve`) using `std::net::TcpListener`.
//!
//! Zero external HTTP crate dependencies — compiles 100% offline with only `std`,
//! `serde_json`, `rustc_hash`, `hsr_data`, `hsr_kernel`, and `hsr_reconcile`.

use crate::freerun::{compare_rollouts_desc, generate_policy_grid, RolloutMetrics};
use hsr_data::character::get_avatar_base_stats;
use hsr_data::AbilityIndex;
use hsr_data::GameDataLoader;
use hsr_kernel::builder::{
    build_battle, BattleSetupSpec, PreBattlePanelStats, TeamMemberSetup,
};
use hsr_kernel::damage::CritMode;
use hsr_kernel::priority_table::ActionKind;
use hsr_kernel::simulator::{BattleSummary, TurnSimulator};
use hsr_kernel::status::StatType;
use hsr_reconcile::{
    find_golden_case, parse_v2_log, reconcile_case_with_loader, ReconcileOptions, GOLDEN_CASES,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct ServeArgs {
    pub host: String,
    pub port: u16,
}

pub fn parse_serve_args(raw: &[String]) -> Result<ServeArgs, String> {
    let mut out = ServeArgs {
        host: "127.0.0.1".to_string(),
        port: 8765,
    };
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--host" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --host")?;
                out.host = v.clone();
            }
            "--port" | "-p" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --port")?;
                out.port = v.parse().map_err(|_| format!("invalid --port: {v}"))?;
            }
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown serve argument: {other}")),
        }
        i += 1;
    }
    Ok(out)
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|e| format!("read request line: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    let trimmed_line = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();

    let mut content_length: usize = 0;
    let mut is_chunked = false;
    loop {
        let mut hline = String::new();
        let hn = reader
            .read_line(&mut hline)
            .map_err(|e| format!("read header: {e}"))?;
        if hn == 0 {
            break;
        }
        let htrimmed = hline.trim_end_matches(['\r', '\n']);
        if htrimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = htrimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim();
            if kl == "content-length" {
                content_length = vl.parse::<usize>().unwrap_or(0);
            } else if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        return Err(format!("request body too large ({content_length} bytes)"));
    }

    let body = if is_chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).map_err(|e| e.to_string())? == 0 {
                break;
            }
            let hex_part = size_line.trim().split(';').next().unwrap_or("0").trim();
            let chunk_size = usize::from_str_radix(hex_part, 16)
                .map_err(|_| format!("invalid chunk size: {hex_part}"))?;
            if chunk_size == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            if out.len() + chunk_size > MAX_BODY_BYTES {
                return Err("chunked body exceeds limit".to_string());
            }
            let mut buf = vec![0u8; chunk_size];
            reader.read_exact(&mut buf).map_err(|e| e.to_string())?;
            out.extend_from_slice(&buf);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        out
    } else if content_length > 0 {
        let mut buf = vec![0u8; content_length];
        reader
            .read_exact(&mut buf)
            .map_err(|e| format!("read body: {e}"))?;
        buf
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest { method, path, body }))
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "OK",
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = status_reason(status);
    let cache_hdr = if content_type.starts_with("text/html") {
        "Cache-Control: no-cache, no-store, must-revalidate\r\n"
    } else {
        ""
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         {cache_hdr}\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn send_json(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_http_response(stream, status, "application/json; charset=utf-8", &bytes)
}

fn send_error(stream: &mut TcpStream, status: u16, detail: &str) -> std::io::Result<()> {
    send_json(stream, status, &json!({ "detail": detail }))
}

fn guess_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|s| s.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn handle_health(ability_index: &AbilityIndex) -> Value {
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let default_workers = ((cpu_count * 3) / 4).clamp(1, cpu_count);
    json!({
        "status": "ok",
        "service": "astral-axis-rust",
        "abilities_indexed": ability_index.abilities.len(),
        "cpu_count": cpu_count,
        "default_workers": default_workers,
    })
}

fn peek_sample_metadata(path: &Path) -> (i64, Vec<String>) {
    let mut stage_id = 0i64;
    let mut team_names: Vec<String> = Vec::new();
    let Ok(file) = fs::File::open(path) else {
        return (stage_id, team_names);
    };
    let reader = BufReader::new(file);
    for line in reader.lines().take(64).map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if stage_id == 0 {
            if let Some(sid) = v.get("stage_id").and_then(Value::as_i64) {
                if sid > 0 {
                    stage_id = sid;
                }
            }
        }
        if team_names.is_empty() {
            for key in ["team_pre_battle", "pre_battle_team", "lineup", "team"] {
                if let Some(arr) = v.get(key).and_then(Value::as_array) {
                    let names: Vec<String> = arr
                        .iter()
                        .filter_map(|m| {
                            m.get("name")
                                .or_else(|| m.get("avatar_name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .collect();
                    if !names.is_empty() {
                        team_names = names;
                        break;
                    }
                }
            }
        }
        if stage_id > 0 && !team_names.is_empty() {
            break;
        }
    }
    (stage_id, team_names)
}

fn handle_samples(repo_root: &Path) -> Value {
    let logs_dir = repo_root.join("battle_logs");
    let mut samples = Vec::new();
    if let Ok(entries) = fs::read_dir(&logs_dir) {
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();
        files.sort();
        for p in files {
            let fname = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let size_bytes = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            let size_kb = ((size_bytes as f64) / 1024.0).round() as u64;
            let golden = GOLDEN_CASES.iter().find(|c| c.log_file == fname);
            let (peek_sid, team_names) = peek_sample_metadata(&p);
            let stage_id = golden.map(|g| g.stage_id).unwrap_or(peek_sid);
            let stage_name = match golden {
                Some(g) => format!("关卡 {} ({})", g.stage_id, g.suite),
                None if stage_id > 0 => format!("关卡 {stage_id}"),
                None => fname.clone(),
            };
            samples.push(json!({
                "filename": fname,
                "size_bytes": size_bytes,
                "size_kb": size_kb,
                "is_golden": golden.is_some(),
                "stage_id": stage_id,
                "stage_name": stage_name,
                "team_names": team_names,
                "label": golden.map(|g| g.suite).unwrap_or(fname.as_str()),
            }));
        }
    }
    json!({ "samples": samples })
}

fn handle_reconcile(
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> Result<Value, (u16, String)> {
    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut temp_path: Option<PathBuf> = None;

    let log_path = if let Some(sf) = body.get("sample_file").and_then(Value::as_str) {
        let safe_name = Path::new(sf)
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| (400, "未提供有效的样本文件名。".to_string()))?;
        let candidate = repo_root.join("battle_logs").join(safe_name);
        if candidate.is_file() {
            candidate
        } else if let Some(gc) = find_golden_case(safe_name) {
            repo_root.join("battle_logs").join(gc.log_file)
        } else {
            return Err((404, format!("未找到样本日志: {safe_name}")));
        }
    } else if let Some(log_text) = body.get("log_text").and_then(Value::as_str) {
        if log_text.trim().is_empty() {
            return Err((400, "请先提供 V2 日志内容或样本文件名。".to_string()));
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!(
            "hsr_reconcile_upload_{}_{}.jsonl",
            std::process::id(),
            ts
        ));
        fs::write(&tmp, log_text)
            .map_err(|e| (500, format!("写入临时日志失败: {e}")))?;
        temp_path = Some(tmp.clone());
        tmp
    } else {
        return Err((400, "请先提供 V2 日志内容或样本文件名。".to_string()));
    };

    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let opts = ReconcileOptions::default();
    let res = reconcile_case_with_loader(&mut loader, &log_path, &opts);
    if let Some(tp) = temp_path {
        let _ = fs::remove_file(tp);
    }
    let out = res.map_err(|e| (400, format!("对账失败: {e}")))?;

    let diff_rows: Vec<Value> = out
        .diff_rows
        .iter()
        .map(|&(av, gt, sim, err)| {
            json!({
                "av": av,
                "gt_damage": gt,
                "sim_damage": sim,
                "rel_err": err,
            })
        })
        .collect();

    Ok(json!({
        "passed": out.is_pass(),
        "log_name": out.log_name,
        "stage_id": out.stage_id,
        "gt_total": out.gt_total,
        "sim_total": out.sim_total,
        "av_budget": out.av_budget,
        "rs_final_av": out.rs_final_av,
        "sim_ms": out.sim_ms,
        "total_s": out.total_s,
        "total_err": out.report.total_err,
        "max_turn_err": out.report.max_turn_err,
        "turns_matched": out.report.turns_matched,
        "turns_total": out.report.turns_total,
        "ults_matched": out.report.ults_matched,
        "ults_total": out.report.ults_total,
        "turn_matched": out.report.turns_matched,
        "turn_total": out.report.turns_total,
        "ult_matched": out.report.ults_matched,
        "ult_total": out.report.ults_total,
        "enemy_hit_mismatches_count": 0,
        "sp_granted": 0,
        "ult_energy_granted": 0.0,
        "golden_total_damage": out.gt_total,
        "sim_total_damage": out.sim_total,
        "av_drift": out.av_drift,
        "triage": {
            "category": format!("{:?}", out.triage.category),
            "hint": out.triage.hint,
            "ratio_gt_over_sim": out.triage.ratio_gt_over_sim,
        },
        "diff_rows": diff_rows,
    }))
}

fn parse_pre_battle_team_from_json(body: &Value, plan: Option<&Value>) -> Result<Vec<TeamMemberSetup>, String> {
    let raw_team = body
        .get("pre_battle_team")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少有效的 pre_battle_team 战前面板数组。".to_string())?;
    if raw_team.is_empty() {
        return Err("pre_battle_team 不能为空。".to_string());
    }

    let mut plan_policies: FxHashMap<String, String> = FxHashMap::default();
    let mut plan_default_targets: FxHashMap<String, String> = FxHashMap::default();
    if let Some(members) = plan.and_then(|p| p.get("members")).and_then(Value::as_array) {
        for mp in members {
            let mname = mp.get("member").and_then(Value::as_str).unwrap_or("");
            let rot = mp.get("rotation").and_then(Value::as_str).unwrap_or("E");
            if !mname.is_empty() {
                let pol = match rot.trim().to_ascii_lowercase().as_str() {
                    "skill" | "e" => "E".to_string(),
                    "basic" | "a" => "A".to_string(),
                    "skill-every-2" | "ea" => "EA".to_string(),
                    "skill-every-3" | "eaa" => "EAA".to_string(),
                    "basic-every-2" | "ae" => "AE".to_string(),
                    other if other.bytes().all(|b| b == b'e' || b == b'a') && !other.is_empty() => {
                        other.to_ascii_uppercase()
                    }
                    _ => "E".to_string(),
                };
                plan_policies.insert(mname.to_string(), pol);
                if let Some(dt) = mp
                    .get("default_target")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    plan_default_targets.insert(mname.to_string(), dt.to_string());
                }
            }
        }
    }

    let mut out = Vec::with_capacity(raw_team.len());
    for item in raw_team {
        let obj = item
            .as_object()
            .ok_or_else(|| "pre_battle_team 元素必须为对象。".to_string())?;
        let uid = obj.get("uid").and_then(Value::as_i64).unwrap_or(0);
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("UID_{uid}"));

        let mut panel_map: FxHashMap<String, f64> = FxHashMap::default();
        if let Some(ps) = obj.get("panel_stats").and_then(Value::as_object) {
            for (k, v) in ps {
                if let Some(n) = v.as_f64() {
                    panel_map.insert(k.clone(), n);
                }
            }
        }
        for (src, dst) in [
            ("max_hp", "MaxHP"),
            ("attack", "Attack"),
            ("defence", "Defence"),
            ("speed", "Speed"),
            ("crit_rate", "CriticalChance"),
            ("crit_dmg", "CriticalDamage"),
            ("break_effect", "BreakDamageAddedRatio"),
            ("energy_regen_rate", "SPRatio"),
            ("effect_hit_rate", "StatusProbability"),
            ("effect_res", "StatusResistance"),
            ("outgoing_healing", "HealRatio"),
            ("elation", "ElationDamageAddedRatio"),
        ] {
            if !panel_map.contains_key(dst) {
                if let Some(v) = obj.get(src).and_then(Value::as_f64) {
                    if v > 0.0 {
                        panel_map.insert(dst.to_string(), v);
                    }
                }
            }
        }

        let mut skill_tree: FxHashMap<i64, i64> = FxHashMap::default();
        if let Some(st) = obj.get("skill_tree").and_then(Value::as_object) {
            for (k, v) in st {
                if let (Ok(id), Some(lv)) = (k.parse::<i64>(), v.as_i64()) {
                    skill_tree.insert(id, lv);
                }
            }
        }

        let mut relic_sets: Vec<(i64, i64)> = Vec::new();
        if let Some(rsets) = obj.get("relic_sets").and_then(Value::as_array) {
            for rs in rsets {
                let sid = rs.get("set_id").and_then(Value::as_i64).unwrap_or(0);
                let req = rs
                    .get("require_num")
                    .or_else(|| rs.get("count"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if sid > 0 && req > 0 && !relic_sets.contains(&(sid, req)) {
                    relic_sets.push((sid, req));
                }
            }
        }

        let lc_id = obj
            .get("light_cone_id")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0);
        let policy = plan_policies
            .get(&name)
            .cloned()
            .unwrap_or_else(|| "E".to_string());
        let default_ally_target = plan_default_targets.get(&name).cloned();

        out.push(TeamMemberSetup {
            avatar_id: uid,
            name,
            level: obj.get("level").and_then(Value::as_i64).unwrap_or(80),
            promotion: Some(obj.get("promotion").and_then(Value::as_i64).unwrap_or(6)),
            eidolon: obj.get("rank").and_then(Value::as_i64).unwrap_or(0),
            enhanced: obj.get("enhanced_id").and_then(Value::as_i64).unwrap_or(0) > 0,
            light_cone_id: lc_id,
            light_cone_level: obj
                .get("light_cone_level")
                .and_then(Value::as_i64)
                .unwrap_or(80),
            light_cone_promotion: Some(
                obj.get("light_cone_promotion")
                    .and_then(Value::as_i64)
                    .unwrap_or(6),
            ),
            light_cone_superimposition: obj
                .get("light_cone_rank")
                .and_then(Value::as_i64)
                .unwrap_or(1),
            relic_sets,
            skill_levels: FxHashMap::default(),
            skill_tree,
            disabled_traces: Vec::new(),
            pre_battle_panel: if panel_map.is_empty() {
                None
            } else {
                Some(PreBattlePanelStats::from_map(panel_map))
            },
            policy,
            default_ally_target,
            initial_energy: obj.get("initial_sp").and_then(Value::as_f64),
            initial_hp: None,
        });
    }
    Ok(out)
}

fn handle_simulate(
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> Result<Value, (u16, String)> {
    let stage_id = body
        .get("stage_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| (400, "缺少 stage_id 参数。".to_string()))?;
    let plan = body.get("plan");
    let team = parse_pre_battle_team_from_json(body, plan)
        .map_err(|e| (400, format!("仿真参数无效: {e}")))?;

    let team_names: Vec<String> = team.iter().map(|m| m.name.clone()).collect();
    let technique_users: Vec<String> = body
        .get("technique_users")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| team_names.clone());
    let extra_maze_buff_ids: Vec<i64> = body
        .get("extra_maze_buff_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let crit_mode = match body
        .get("crit_mode")
        .and_then(Value::as_str)
        .unwrap_or("expected")
        .to_ascii_lowercase()
        .as_str()
    {
        "always" => CritMode::Always,
        "never" => CritMode::Never,
        _ => CritMode::Expected,
    };
    let av_budget = body
        .get("av_budget")
        .and_then(Value::as_f64)
        .unwrap_or(450.0);
    let max_steps = body
        .get("max_steps")
        .and_then(Value::as_u64)
        .unwrap_or(220) as usize;

    let spec = BattleSetupSpec {
        stage_id,
        team,
        technique_users,
        extra_maze_buff_ids,
        initial_sp: 3,
        initial_energies: FxHashMap::default(),
        override_initial_hps: FxHashMap::default(),
        auto_ult: true,
        crit_mode: Some(crit_mode),
        team_leader: body
            .get("team_leader")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_element: body
            .get("entry_element")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_toughness: body.get("entry_toughness").and_then(Value::as_f64),
        defer_opening_drain: false,
    };

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let mut sim = build_battle(&mut loader, &spec)
        .map_err(|e| (400, format!("构建战斗失败: {e}")))?;
    let summary = sim
        .run_until_av(av_budget, max_steps)
        .map_err(|e| (500, format!("运行仿真失败: {e}")))?;

    let challenge_mode = loader.tables.detect_challenge_mode(stage_id);
    Ok(build_simulate_response(
        &sim,
        &summary,
        stage_id,
        &challenge_mode,
        plan,
    ))
}

fn handle_catalog(repo_root: &Path, ability_index: &Arc<AbilityIndex>) -> Value {
    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let light_cones: Vec<Value> = loader
        .tables
        .list_catalog_light_cones()
        .into_iter()
        .map(|(id, name, path, rarity)| {
            json!({
                "id": id,
                "name": name,
                "path": path,
                "path_cn": hsr_data::excel::path_cn(&path),
                "rarity": rarity,
            })
        })
        .collect();
    let relic_sets: Vec<Value> = loader
        .tables
        .list_catalog_relic_sets()
        .into_iter()
        .map(|(id, name, is_planar)| {
            json!({
                "id": id,
                "name": name,
                "is_planar": is_planar,
            })
        })
        .collect();
    json!({
        "light_cones": light_cones,
        "relic_sets": relic_sets,
    })
}

fn handle_sandbox_simulate(
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> Result<Value, (u16, String)> {
    let enemy_count = body
        .get("enemy_count")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, 5) as usize;
    let enemy_level = body
        .get("enemy_level")
        .and_then(Value::as_i64)
        .unwrap_or(95)
        .clamp(1, 120) as i32;
    let weakness_match = body
        .get("weakness_match")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let base_res = if let Some(r) = body.get("enemy_res").and_then(Value::as_f64) {
        r.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let always_broken = body
        .get("always_broken")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let ignore_elation_debt = body
        .get("ignore_elation_debt")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enemy_toughness = body
        .get("enemy_toughness")
        .and_then(Value::as_f64)
        .unwrap_or(100.0)
        .max(0.0);
    let av_budget = body
        .get("av_budget")
        .and_then(Value::as_f64)
        .unwrap_or(300.0)
        .clamp(50.0, 600.0);
    let optimize = body
        .get("optimize")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let crit_mode = match body
        .get("crit_mode")
        .and_then(Value::as_str)
        .unwrap_or("expected")
        .to_ascii_lowercase()
        .as_str()
    {
        "always" => CritMode::Always,
        "never" => CritMode::Never,
        _ => CritMode::Expected,
    };

    // Valid carrier stage for loading official DataTables; enemies & waves are completely replaced.
    let carrier_stage_id = body
        .get("stage_id")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0)
        .unwrap_or(30127121);

    let plan = body.get("plan");
    let mut team = parse_pre_battle_team_from_json(body, plan)
        .map_err(|e| (400, format!("木桩仿真参数无效: {e}")))?;

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));

    // Apply exact base stat delta if the user swapped a character's light cone in the sandbox.
    if let Some(raw_team) = body.get("pre_battle_team").and_then(Value::as_array) {
        for (member, raw_obj) in team.iter_mut().zip(raw_team.iter()) {
            let orig_lc = raw_obj
                .get("orig_light_cone_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let new_lc = member.light_cone_id.unwrap_or(0);
            if orig_lc > 0 && new_lc > 0 && orig_lc != new_lc {
                let orig_lv = raw_obj
                    .get("orig_light_cone_level")
                    .and_then(Value::as_i64)
                    .unwrap_or(80);
                let orig_pro = raw_obj
                    .get("orig_light_cone_promotion")
                    .and_then(Value::as_i64)
                    .unwrap_or(6);
                let new_lv = member.light_cone_level;
                let new_pro = member.light_cone_promotion.unwrap_or(6);
                if let (Some((ohp, oatk, odef)), Some((nhp, natk, ndef))) = (
                    loader
                        .tables
                        .get_equipment_base_stats(orig_lc, orig_lv, orig_pro),
                    loader
                        .tables
                        .get_equipment_base_stats(new_lc, new_lv, new_pro),
                ) {
                    if let Some(ref mut panel) = member.pre_battle_panel {
                        let dhp = nhp - ohp;
                        let datk = natk - oatk;
                        let ddef = ndef - odef;
                        if let Some(v) = panel.raw.get_mut("MaxHP") {
                            *v = (*v + dhp).max(1.0);
                        }
                        if let Some(v) = panel.raw.get_mut("Attack") {
                            *v = (*v + datk).max(1.0);
                        }
                        if let Some(v) = panel.raw.get_mut("Defence") {
                            *v = (*v + ddef).max(1.0);
                        }
                    }
                }
            }
        }
    }

    // Standard benchmark uses all 7 elemental weaknesses when `weakness_match` is enabled.
    let dummy_weaknesses: Vec<String> = if weakness_match {
        [
            "Physical",
            "Fire",
            "Ice",
            "Lightning",
            "Wind",
            "Quantum",
            "Imaginary",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    } else {
        Vec::new()
    };

    let team_names: Vec<String> = team.iter().map(|m| m.name.clone()).collect();
    let technique_users: Vec<String> = body
        .get("technique_users")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| team_names.clone());
    let extra_maze_buff_ids: Vec<i64> = body
        .get("extra_maze_buff_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    let spec = BattleSetupSpec {
        stage_id: carrier_stage_id,
        team: team.clone(),
        technique_users,
        extra_maze_buff_ids,
        initial_sp: body
            .get("initial_sp")
            .and_then(Value::as_i64)
            .unwrap_or(3) as i32,
        initial_energies: FxHashMap::default(),
        override_initial_hps: FxHashMap::default(),
        auto_ult: true,
        crit_mode: Some(crit_mode),
        team_leader: body
            .get("team_leader")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_element: None,
        entry_toughness: None,
        defer_opening_drain: false,
    };

    let continuous_skill_caps: FxHashMap<String, hsr_kernel::vm::executor::ContinuousSkillCap> =
        body.get("continuous_skill_caps")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| {
                        let max_skills = v
                            .get("max_skills")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize);
                        let max_count_layers = v
                            .get("max_count_layers")
                            .and_then(Value::as_i64)
                            .map(|n| n as i32);
                        (
                            k.clone(),
                            hsr_kernel::vm::executor::ContinuousSkillCap {
                                max_skills,
                                max_count_layers,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
    let rng_seed: Option<u64> = body.get("rng_seed").and_then(Value::as_u64);
    let mc_trials: usize = body
        .get("mc_trials")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(200) as usize;
    let base_sim = hsr_kernel::builder::build_battle_with_hook(
        &mut loader,
        &spec,
        Some(|s: &mut TurnSimulator| {
            s.world.record_break_damage = true;
            s.world.continuous_skill_caps = continuous_skill_caps.clone();
            if let Some(seed) = rng_seed {
                s.world.set_free_run_rng_seed(Some(seed));
            }
            s.replace_with_dummy_enemies(
                enemy_count,
                enemy_level,
                base_res,
                enemy_toughness,
                &dummy_weaknesses,
                always_broken,
            );
        }),
    )
    .map_err(|e| (400, format!("构建木桩战斗失败: {e}")))?;

    let mut chosen_policies: Vec<(String, String)> = team
        .iter()
        .map(|m| (m.name.clone(), m.policy.clone()))
        .collect();
    let max_steps = 360usize;

    let mut ally_target_notes: Vec<String> = Vec::new();
    let ult_target_overrides: FxHashMap<String, Vec<String>> = body
        .get("ult_target_overrides")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    let seq: Vec<String> = v
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if seq.is_empty() {
                        None
                    } else {
                        Some((k.clone(), seq))
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let min_special_sp_for_ult: FxHashMap<String, f64> = body
        .get("min_special_sp_for_ult")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_f64().map(|x| (k.clone(), x)))
                .collect()
        })
        .unwrap_or_default();
    let skip_first_ult_threshold = body
        .get("skip_first_ult_threshold")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut mc_stats_json: Value = Value::Null;
    let (sim, summary) = if mc_trials > 0 && !optimize {
        let seed_base = rng_seed.unwrap_or(1);
        let mut results: Vec<(f64, i32, TurnSimulator, hsr_kernel::simulator::BattleSummary)> =
            Vec::with_capacity(mc_trials);
        for t in 0..mc_trials {
            let mut s = base_sim.clone();
            s.world.set_free_run_rng_seed(Some(seed_base.wrapping_add(t as u64 * 1_000_003)));
            let sum = if !ult_target_overrides.is_empty() || !min_special_sp_for_ult.is_empty() {
                s.auto_ult = false;
                s.world.auto_ult = false;
                if !s.battle_started {
                    s.start_battle(false)
                        .map_err(|e| (500, format!("启动木桩战斗失败: {e}")))?;
                }
                let mut ult_counts: FxHashMap<String, usize> = FxHashMap::default();
                let mut turns = 0usize;
                while turns < max_steps && s.peek_landing_av() <= av_budget + 1e-6 {
                    let mut guard = 0usize;
                    let mut blocked_this_step: FxHashSet<String> = FxHashSet::default();
                    while guard < 32 {
                        guard += 1;
                        let ready = s
                            .world
                            .entities
                            .iter()
                            .find(|e| {
                                if e.is_enemy
                                    || e.is_countdown
                                    || e.is_battle_event
                                    || e.current_hp <= 0.0
                                    || blocked_this_step.contains(&e.name)
                                    || !s.can_cast_ultimate(&e.name)
                                {
                                    return false;
                                }
                                if let Some(&min_sp) = min_special_sp_for_ult.get(&e.name) {
                                    let cast_n = ult_counts.get(&e.name).copied().unwrap_or(0);
                                    if !(skip_first_ult_threshold && cast_n == 0) {
                                        let total_sp = e.energy + e.extra_special_sp;
                                        if total_sp + 1e-6 < min_sp {
                                            return false;
                                        }
                                    }
                                }
                                true
                            })
                            .map(|e| e.name.clone());
                        let Some(actor) = ready else { break };
                        let idx_val = ult_counts.get(&actor).copied().unwrap_or(0);
                        let tgt_arg = ult_target_overrides
                            .get(&actor)
                            .and_then(|seq| seq.get(idx_val).or_else(|| seq.last()).cloned())
                            .map(|tt| vec![tt]);
                        if !s
                            .cast_ultimate(&actor, tgt_arg)
                            .map_err(|e| (500, format!("施放终结技失败: {e}")))?
                        {
                            blocked_this_step.insert(actor);
                            continue;
                        }
                        *ult_counts.entry(actor).or_insert(0) += 1;
                    }
                    if s.peek_landing_av() > av_budget + 1e-6 {
                        break;
                    }
                    match s.step(None, None) {
                        Ok(Some(_)) => turns += 1,
                        Ok(None) => break,
                        Err(e) => return Err((500, format!("运行木桩仿真失败: {e}"))),
                    }
                }
                let rem = max_steps.saturating_sub(turns).max(1);
                s.run_until_av(av_budget, rem)
                    .map_err(|e| (500, format!("汇总木桩结果失败: {e}")))?
            } else {
                s.run_until_av(av_budget, max_steps)
                    .map_err(|e| (500, format!("运行木桩仿真失败: {e}")))?
            };
            let gp: i32 = s
                .world
                .entities
                .iter()
                .filter(|e| !e.is_enemy && !e.is_countdown && !e.is_battle_event)
                .map(|e| s.world.skill_count_layers(&e.name))
                .sum();
            results.push((sum.total_damage, gp, s, sum));
        }
        results.sort_by(|a, b| a.0.total_cmp(&b.0));
        let dmgs: Vec<f64> = results.iter().map(|x| x.0).collect();
        let gps: Vec<i32> = results.iter().map(|x| x.1).collect();
        let mean = dmgs.iter().sum::<f64>() / dmgs.len() as f64;
        let gp_mean = gps.iter().sum::<i32>() as f64 / gps.len() as f64;
        let p50 = dmgs[dmgs.len() / 2];
        let p90 = dmgs[(dmgs.len() * 9 / 10).min(dmgs.len() - 1)];
        let min_d = *dmgs.first().unwrap_or(&0.0);
        let max_d = *dmgs.last().unwrap_or(&0.0);
        mc_stats_json = json!({
            "trials": mc_trials,
            "mean": mean,
            "min": min_d,
            "p50": p50,
            "p90": p90,
            "max": max_d,
            "grand_prize_mean": gp_mean,
            "grand_prize_min": gps.iter().min().copied().unwrap_or(0),
            "grand_prize_max": gps.iter().max().copied().unwrap_or(0),
        });
        let mid = results.len() / 2;
        let (_, _, s_mid, sum_mid) = results.swap_remove(mid);
        (s_mid, sum_mid)
    } else if optimize {
        let candidates = vec!["E".to_string(), "EA".to_string(), "EAA".to_string(), "A".to_string()];
        let grid = generate_policy_grid(&team_names, &candidates, &BTreeMap::new());
        let n_jobs = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 12)
            .min(grid.len().max(1));
        let next_idx = Mutex::new(0usize);
        let best_cell: Mutex<Option<RolloutMetrics>> = Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let next_idx = &next_idx;
                let best_cell = &best_cell;
                let grid = &grid;
                let wb = base_sim.clone();
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || loop {
                        let idx = {
                            let mut g = next_idx.lock().unwrap();
                            if *g >= grid.len() {
                                break;
                            }
                            let c = *g;
                            *g += 1;
                            c
                        };
                        if let Ok((m, _)) = crate::freerun::evaluate_cloned_rollout(
                            &wb,
                            grid[idx].clone(),
                            av_budget,
                            max_steps,
                        ) {
                            let mut bg = best_cell.lock().unwrap();
                            if bg
                                .as_ref()
                                .is_none_or(|cur| compare_rollouts_desc(&m, cur) == std::cmp::Ordering::Less)
                            {
                                *bg = Some(m);
                            }
                        }
                    })
                    .expect("spawn sandbox search worker");
            }
        });
        let pre_beam_winner = best_cell.into_inner().unwrap();
        if let Some(ref best_m) = pre_beam_winner {
            chosen_policies = best_m.policies.clone();
        }
        let sb_priors = crate::beam::SolverPriors::from_setup(&spec);
        let sb_profile = std::sync::Arc::new(crate::solver::detect_profiles_with_priors(
            &base_sim,
            Some(&sb_priors),
        ));
        let bcfg = crate::beam::BeamConfig {
            beam_width: 8,
            max_windows: 28,
            av_budget,
            max_turns: max_steps,
            workers: n_jobs,
            priors: sb_priors,
            profile: sb_profile,
        };
        let mut targeted_base = base_sim.clone();
        if let Some(ref pbw) = pre_beam_winner {
            if let Ok(js) = crate::beam::sweep_joint_ally_targets(
                &targeted_base,
                &chosen_policies,
                pbw,
                &bcfg,
            ) {
                for (sup, ally) in &js.best_targets {
                    if let Some(e) = targeted_base.world.get_entity_mut(sup) {
                        e.default_ally_target = Some(ally.clone());
                    }
                    ally_target_notes.push(format!("{sup}:全局->{ally}"));
                }
            }
        }
        let bres = crate::beam::beam_search_ult_timing(&targeted_base, chosen_policies.clone(), &bcfg)
            .map_err(|e| (500, format!("木桩自动搜轴失败: {e}")))?;
        let mut final_m = bres.best_metrics;
        let mut final_sum = bres.best_summary;
        let mut final_sim = bres.best_sim;
        let mut seed_decisions = bres.best_decisions;

        let mut global_changes: Vec<(String, String)> = Vec::new();
        if let Ok(tres) = crate::beam::refine_ally_targets(
            &targeted_base,
            &chosen_policies,
            &seed_decisions,
            (final_m.clone(), final_sum.clone(), final_sim.clone()),
            &bcfg,
        ) {
            for c in &tres.changes {
                ally_target_notes.push(format!("{}:{}->{}", c.actor, c.scope, c.target));
                if c.scope == "全局单体目标" {
                    global_changes.push((c.actor.clone(), c.target.clone()));
                }
            }
            if compare_rollouts_desc(&tres.best_metrics, &final_m) == std::cmp::Ordering::Less {
                final_m = tres.best_metrics;
                final_sum = tres.best_summary;
                final_sim = tres.best_sim;
            }
        }
        let mut final_base = targeted_base.clone();
        if !global_changes.is_empty() {
            let mut retargeted_base = targeted_base.clone();
            for (sup, ally) in &global_changes {
                if let Some(e) = retargeted_base.world.get_entity_mut(sup) {
                    e.default_ally_target = Some(ally.clone());
                }
            }
            let p5_cfg = crate::beam::BeamConfig {
                beam_width: 4,
                max_windows: 20,
                av_budget,
                max_turns: max_steps,
                workers: n_jobs,
                priors: bcfg.priors.clone(),
                profile: bcfg.profile.clone(),
            };
            if let Ok(p5) = crate::beam::beam_search_ult_timing(
                &retargeted_base,
                chosen_policies.clone(),
                &p5_cfg,
            ) {
                if compare_rollouts_desc(&p5.best_metrics, &final_m) == std::cmp::Ordering::Less {
                    final_m = p5.best_metrics;
                    final_sum = p5.best_summary;
                    final_sim = p5.best_sim;
                    seed_decisions = p5.best_decisions;
                    final_base = retargeted_base;
                }
            }
        }
        // Final lightweight per-action E/A polish on the winning sandbox axis.
        if let Ok(ea_res) = crate::beam::refine_per_action_ea_with_flips(
            &final_base,
            &chosen_policies,
            &seed_decisions,
            &[],
            (final_m.clone(), final_sum.clone(), final_sim.clone()),
            &bcfg,
            2,
        ) {
            if compare_rollouts_desc(&ea_res.best_metrics, &final_m) == std::cmp::Ordering::Less {
                final_sum = ea_res.best_summary;
                final_sim = ea_res.best_sim;
            }
        }
        (final_sim, final_sum)
    } else if !ult_target_overrides.is_empty() || !min_special_sp_for_ult.is_empty() {
        let mut s = base_sim;
        s.auto_ult = false;
        s.world.auto_ult = false;
        if !s.battle_started {
            s.start_battle(false)
                .map_err(|e| (500, format!("启动木桩战斗失败: {e}")))?;
        }
        let mut ult_counts: FxHashMap<String, usize> = FxHashMap::default();
        let mut turns = 0usize;
        while turns < max_steps && s.peek_landing_av() <= av_budget + 1e-6 {
            let mut guard = 0usize;
            let mut blocked_this_step: FxHashSet<String> = FxHashSet::default();
            while guard < 32 {
                guard += 1;
                let ready = s
                    .world
                    .entities
                    .iter()
                    .find(|e| {
                        if e.is_enemy
                            || e.is_countdown
                            || e.is_battle_event
                            || e.current_hp <= 0.0
                            || blocked_this_step.contains(&e.name)
                            || !s.can_cast_ultimate(&e.name)
                        {
                            return false;
                        }
                        if let Some(&min_sp) = min_special_sp_for_ult.get(&e.name) {
                            let cast_n = ult_counts.get(&e.name).copied().unwrap_or(0);
                            if !(skip_first_ult_threshold && cast_n == 0) {
                                let total_sp = e.energy + e.extra_special_sp;
                                if total_sp + 1e-6 < min_sp {
                                    return false;
                                }
                            }
                        }
                        true
                    })
                    .map(|e| e.name.clone());
                let Some(actor) = ready else {
                    break;
                };
                let idx_val = ult_counts.get(&actor).copied().unwrap_or(0);
                let tgt_arg = ult_target_overrides
                    .get(&actor)
                    .and_then(|seq| seq.get(idx_val).or_else(|| seq.last()).cloned())
                    .map(|t| vec![t]);
                if !s
                    .cast_ultimate(&actor, tgt_arg)
                    .map_err(|e| (500, format!("施放终结技失败: {e}")))?
                {
                    blocked_this_step.insert(actor);
                    continue;
                }
                *ult_counts.entry(actor).or_insert(0) += 1;
            }
            if s.peek_landing_av() > av_budget + 1e-6 {
                break;
            }
            match s.step(None, None) {
                Ok(Some(_)) => turns += 1,
                Ok(None) => break,
                Err(e) => return Err((500, format!("运行木桩仿真失败: {e}"))),
            }
        }
        let rem = max_steps.saturating_sub(turns).max(1);
        let sum = s
            .run_until_av(av_budget, rem)
            .map_err(|e| (500, format!("汇总木桩结果失败: {e}")))?;
        (s, sum)
    } else {
        let mut s = base_sim;
        let sum = s
            .run_until_av(av_budget, max_steps)
            .map_err(|e| (500, format!("运行木桩仿真失败: {e}")))?;
        (s, sum)
    };

    let mut resp = build_simulate_response(&sim, &summary, carrier_stage_id, "Other", plan);
    if let Some(obj) = resp.as_object_mut() {
        obj.insert(
            "sandbox".to_string(),
            json!({
                "enemy_count": enemy_count,
                "enemy_level": enemy_level,
                "weakness_match": weakness_match,
                "base_res": base_res,
                "enemy_toughness": enemy_toughness,
                "always_broken": always_broken,
                "ignore_elation_debt": ignore_elation_debt,
                "av_budget": av_budget,
                "optimized": optimize,
                "best_policies": chosen_policies.into_iter().collect::<BTreeMap<String, String>>(),
                "ally_targets": ally_target_notes,
                "grand_prize_total": sim
                    .world
                    .entities
                    .iter()
                    .filter(|e| !e.is_enemy && !e.is_countdown && !e.is_battle_event)
                    .map(|e| sim.world.skill_count_layers(&e.name))
                    .sum::<i32>(),
                "mc_stats": mc_stats_json,
            }),
        );
        if let Some(meta) = obj.get_mut("meta").and_then(Value::as_object_mut) {
            let mut tags = vec![format!("{enemy_level}级{enemy_count}敌")];
            if weakness_match {
                tags.push("全弱点".to_string());
            }
            if base_res.abs() < 1e-9 {
                tags.push("无抗性".to_string());
            }
            tags.push("无交互".to_string());
            if always_broken {
                tags.push("全程破韧".to_string());
            }
            if ignore_elation_debt {
                tags.push("不计欢愉负债".to_string());
            }
            tags.push(format!("{:.0}AV", av_budget));
            meta.insert("stage_name".to_string(), json!(format!("木桩沙盒 · {}", tags.join(" · "))));
            meta.insert("challenge_mode_label".to_string(), json!("木桩沙盒"));
            meta.insert("scoring_mode_label".to_string(), json!("总伤对比"));
        }
    }
    Ok(resp)
}

fn cycle_for_mode(av: f64, challenge_mode: &str) -> i32 {
    if challenge_mode == "Peak" {
        if av <= 300.0 {
            0
        } else {
            ((av - 300.0) / 100.0).ceil() as i32
        }
    } else if av <= 150.0 {
        0
    } else {
        ((av - 150.0) / 100.0).ceil() as i32
    }
}

fn challenge_mode_label(mode: &str) -> &'static str {
    match mode {
        "MoC" => "混沌回忆",
        "PF" => "虚构叙事",
        "AS" => "末日幻影",
        "Peak" => "异相仲裁",
        _ => "常规",
    }
}

fn build_simulate_response(
    sim: &TurnSimulator,
    summary: &BattleSummary,
    stage_id: i64,
    challenge_mode: &str,
    plan: Option<&Value>,
) -> Value {
    let mut enemy_names: FxHashSet<String> = FxHashSet::default();
    let mut team_set: FxHashSet<String> = FxHashSet::default();
    let mut summon_to_master: FxHashMap<String, String> = FxHashMap::default();
    for e in &sim.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.clone());
        } else if !e.is_countdown && !e.is_battle_event && !e.is_memosprite && !e.is_stage_controller {
            team_set.insert(e.name.clone());
        } else if let Some(ref master) = e.master_name {
            if !master.is_empty() {
                summon_to_master.insert(e.name.clone(), master.clone());
            }
        }
    }

    let mut dmg_by_owner: BTreeMap<String, f64> = BTreeMap::new();
    let mut hits_by_owner: BTreeMap<String, usize> = BTreeMap::new();
    let mut dmg_by_type: BTreeMap<String, f64> = BTreeMap::new();
    let mut action_dmg_by_type: Vec<BTreeMap<String, f64>> = vec![BTreeMap::new(); sim.turn_log.len()];
    let mut action_dmg_by_target: Vec<BTreeMap<String, f64>> = vec![BTreeMap::new(); sim.turn_log.len()];
    let mut player_dmg_events: Vec<(f64, f64)> = Vec::new();
    let mut damage_in_150av = 0.0_f64;

    // Map each damage_log entry to the nearest turn_log entry with matching AV & actor (or fallback owner).
    let mut turn_cursor = 0usize;
    for rec in &sim.world.damage_log {
        if enemy_names.contains(&rec.attacker_id) {
            continue;
        }
        let owner = if team_set.contains(&rec.attacker_id) {
            rec.attacker_id.clone()
        } else if let Some(master) = summon_to_master.get(&rec.attacker_id) {
            master.clone()
        } else {
            continue;
        };
        let dmg = rec.breakdown.final_damage;
        let sk_key = if rec.skill_type.is_empty() {
            "Other".to_string()
        } else {
            rec.skill_type.clone()
        };
        *dmg_by_owner.entry(owner.clone()).or_insert(0.0) += dmg;
        *hits_by_owner.entry(owner).or_insert(0) += 1;
        *dmg_by_type.entry(sk_key.clone()).or_insert(0.0) += dmg;
        if dmg > 0.0 {
            player_dmg_events.push((rec.av, dmg));
            if rec.av <= 150.0 + 1e-4 {
                damage_in_150av += dmg;
            }
        }
        // Best-effort match to timeline turn row for per-card breakdown
        if !sim.turn_log.is_empty() {
            while turn_cursor + 1 < sim.turn_log.len()
                && sim.turn_log[turn_cursor].av < rec.av - 0.05
            {
                turn_cursor += 1;
            }
            let mut matched_idx = turn_cursor;
            let end_probe = (turn_cursor + 12).min(sim.turn_log.len());
            for probe in turn_cursor..end_probe {
                let ev = &sim.turn_log[probe];
                if ev.av > rec.av + 0.05 {
                    break;
                }
                if ev.actor_name == rec.attacker_id && ev.damage_dealt > 0.0 {
                    matched_idx = probe;
                    break;
                }
            }
            *action_dmg_by_type[matched_idx]
                .entry(sk_key)
                .or_insert(0.0) += dmg;
            *action_dmg_by_target[matched_idx]
                .entry(rec.target_id.clone())
                .or_insert(0.0) += dmg;
        }
    }

    // Sliding 150-AV peak burst window (feifeifox-style "最高爆发窗口").
    let mut peak_150_dmg = 0.0_f64;
    let mut peak_150_start = 0.0_f64;
    let mut peak_150_end = 0.0_f64;
    if !player_dmg_events.is_empty() {
        player_dmg_events.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut left = 0usize;
        let mut running = 0.0_f64;
        for right in 0..player_dmg_events.len() {
            running += player_dmg_events[right].1;
            while left < right && player_dmg_events[right].0 - player_dmg_events[left].0 > 150.0 + 1e-4 {
                running -= player_dmg_events[left].1;
                left += 1;
            }
            if running > peak_150_dmg {
                peak_150_dmg = running;
                peak_150_start = player_dmg_events[left].0;
                peak_150_end = (peak_150_start + 150.0).min(summary.final_av.max(player_dmg_events[right].0));
            }
        }
    }

    let mut action_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut ult_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut extra_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut followup_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut turn_cnt: BTreeMap<String, usize> = BTreeMap::new();
    let mut ult_cnt: BTreeMap<String, usize> = BTreeMap::new();
    let mut wave_clear_avs: Vec<f64> = Vec::new();
    let mut last_wave_seen = 1i32;
    let mut prev_sp: Option<i32> = None;

    let mut timeline = Vec::with_capacity(sim.turn_log.len());
    for (idx, ev) in sim.turn_log.iter().enumerate() {
        if ev.wave > last_wave_seen {
            wave_clear_avs.push((ev.av * 100.0).round() / 100.0);
            last_wave_seen = ev.wave;
        }
        let is_enemy = enemy_names.contains(&ev.actor_name);
        let is_ult = ev.action_kind == "Ultimate";
        let is_aha = ev.action_kind == "Elation" || ev.actor_name.contains("Elation");
        let is_extra = ev.action_kind.contains("Extra");
        let is_system =
            ev.actor_name.starts_with("__") || ev.actor_name.starts_with("BattleEvent_");
        let side = if is_system {
            "system"
        } else if is_enemy {
            "enemy"
        } else {
            "ally"
        };
        let is_servant = side == "ally" && !team_set.contains(&ev.actor_name);
        let mut t_idx = None;
        let mut u_idx = None;
        if side == "ally" && !is_servant {
            if is_ult {
                let c = ult_cnt.entry(ev.actor_name.clone()).or_insert(0);
                *c += 1;
                u_idx = Some(*c);
                *ult_counts.entry(ev.actor_name.clone()).or_insert(0) += 1;
            } else if matches!(
                ev.action_kind.as_str(),
                "Basic" | "Skill" | "Normal" | "BPSkill"
            ) {
                let c = turn_cnt.entry(ev.actor_name.clone()).or_insert(0);
                *c += 1;
                t_idx = Some(*c);
                *action_counts.entry(ev.actor_name.clone()).or_insert(0) += 1;
            } else if is_extra {
                *extra_counts.entry(ev.actor_name.clone()).or_insert(0) += 1;
            } else {
                *followup_counts.entry(ev.actor_name.clone()).or_insert(0) += 1;
            }
        }
        let operable = side == "ally" && (t_idx.is_some() || u_idx.is_some());
        let sp_delta = prev_sp.map(|p| ev.sp_after - p).unwrap_or(0);
        prev_sp = Some(ev.sp_after);
        let ev_dmg = {
            let d = (ev.damage_dealt * 100.0).round() / 100.0;
            if d.abs() < 1e-9 { 0.0 } else { d }
        };
        timeline.push(json!({
            "seq": idx + 1,
            "av": (ev.av * 100.0).round() / 100.0,
            "cycle": ev.cycle,
            "wave": ev.wave,
            "side": side,
            "actor": ev.actor_name,
            "actor_uid": null,
            "is_enemy": is_enemy,
            "is_ult": is_ult,
            "is_aha": is_aha,
            "is_extra": is_extra,
            "is_followup": side == "ally" && !operable && !is_extra,
            "operable": operable,
            "action_type": ev.action_kind,
            "skill_id": 0,
            "skill_name": ev.ability_name,
            "targets": ev.targets,
            "target_scope": if ev.targets.len() > 1 { "aoe" } else if ev.targets.len() == 1 { "single" } else { "" },
            "damage": ev_dmg,
            "damage_by_type": action_dmg_by_type[idx],
            "damage_by_target": action_dmg_by_target[idx],
            "turn_index_for_actor": t_idx,
            "ult_index_for_actor": u_idx,
            "sp_after": ev.sp_after,
            "sp_delta": sp_delta,
            "energy_changes": [],
            "heal_total": 0.0,
            "shield_total": 0.0,
            "state_after": null,
            "note": if is_aha { "阿哈时刻" } else if is_extra { "额外回合" } else if is_servant { "忆灵技" } else if is_system { "关卡机制" } else { "" },
        }));
    }

    let player_total_dmg: f64 = dmg_by_owner.values().sum();
    let dpav = if summary.final_av > 1e-6 {
        player_total_dmg / summary.final_av
    } else {
        player_total_dmg
    };

    // Remaining living enemies (for feifeifox-style timeout HP callout banner).
    let mut remaining_enemies: Vec<Value> = Vec::new();
    for e in &sim.world.entities {
        if !e.is_enemy || e.is_countdown || e.is_battle_event || e.is_departed {
            continue;
        }
        if e.current_hp > 0.0 || e.is_infinite_hp {
            let max_hp_safe = if e.base_max_hp.is_finite() { e.base_max_hp } else { 0.0 };
            let cur_hp_safe = if e.current_hp.is_finite() { e.current_hp } else { 0.0 };
            remaining_enemies.push(json!({
                "name": e.name,
                "is_boss": e.is_boss,
                "current_hp": (cur_hp_safe * 10.0).round() / 10.0,
                "max_hp": (max_hp_safe * 10.0).round() / 10.0,
                "is_infinite_hp": e.is_infinite_hp,
                "phase": e.monster_phase.max(1),
                "max_phase": e.max_phase.max(1),
                "current_toughness": (e.current_toughness * 10.0).round() / 10.0,
                "max_toughness": (e.max_toughness * 10.0).round() / 10.0,
                "is_broken": e.is_broken,
                "level": e.level,
            }));
        }
    }

    // Per-member in-battle speed, turn/ult/extra/followup counts, hits, and damage share.
    let mut member_summaries: Vec<Value> = Vec::new();
    for e in &sim.world.entities {
        if e.is_enemy || e.is_countdown || e.is_battle_event || e.is_memosprite || e.is_stage_controller {
            continue;
        }
        let eff_spd = sim
            .world
            .calculate_entity_stat_ref(&e.name, StatType::Speed, false, None);
        let dmg = dmg_by_owner.get(&e.name).copied().unwrap_or(0.0);
        let hits = hits_by_owner.get(&e.name).copied().unwrap_or(0);
        let share = if player_total_dmg > 0.0 {
            dmg / player_total_dmg
        } else {
            0.0
        };
        member_summaries.push(json!({
            "name": e.name,
            "uid": e.avatar_id,
            "base_speed": (e.base_speed * 10.0).round() / 10.0,
            "in_battle_speed": (if eff_spd.is_finite() { eff_spd } else { e.base_speed } * 10.0).round() / 10.0,
            "turn_count": action_counts.get(&e.name).copied().unwrap_or(0),
            "ult_count": ult_counts.get(&e.name).copied().unwrap_or(0),
            "extra_count": extra_counts.get(&e.name).copied().unwrap_or(0),
            "followup_count": followup_counts.get(&e.name).copied().unwrap_or(0),
            "damage": (dmg * 100.0).round() / 100.0,
            "hit_count": hits,
            "damage_share": share,
            "current_energy": (e.energy * 10.0).round() / 10.0,
            "max_energy": (e.max_energy * 10.0).round() / 10.0,
            "current_hp": if e.current_hp.is_finite() { e.current_hp.round() } else { 0.0 },
            "max_hp": if e.base_max_hp.is_finite() { e.base_max_hp.round() } else { 0.0 },
        }));
    }

    let final_cycle = cycle_for_mode(summary.final_av, challenge_mode);
    let mode_label = challenge_mode_label(challenge_mode);
    let audit = hsr_kernel::audit::audit_turn_log(sim);
    let diagnostics: Vec<Value> = audit
        .issues
        .iter()
        .filter(|i| i.severity != hsr_kernel::audit::AuditSeverity::Notice)
        .map(|i| {
            json!({
                "severity": match i.severity {
                    hsr_kernel::audit::AuditSeverity::Error => "error",
                    hsr_kernel::audit::AuditSeverity::Warning => "warning",
                    hsr_kernel::audit::AuditSeverity::Notice => "info",
                },
                "code": i.code,
                "av": (i.av * 100.0).round() / 100.0,
                "actor": i.actor,
                "message": i.message,
            })
        })
        .collect();
    json!({
        "meta": {
            "stage_id": stage_id,
            "stage_name": format!("关卡 {stage_id}"),
            "challenge_mode": challenge_mode,
            "challenge_mode_label": mode_label,
            "scoring_mode": if challenge_mode == "MoC" { "moc_cycle" } else if challenge_mode == "PF" { "pf_score" } else if challenge_mode == "AS" { "as_av" } else { "anomaly_av" },
            "scoring_mode_label": if challenge_mode == "MoC" { "混沌轮次" } else if challenge_mode == "PF" { "虚构总分" } else { "总伤 / AV" },
            "cleared": summary.victory,
            "team_wiped": summary.defeat,
            "final_av": (summary.final_av * 100.0).round() / 100.0,
            "final_cycle": final_cycle,
            "moc_cycles": final_cycle,
            "global_cycle": final_cycle,
            "final_wave_av": (summary.final_av * 100.0).round() / 100.0,
            "wave_avs": wave_clear_avs,
            "final_wave": summary.final_wave,
            "steps": summary.total_actions,
            "total_damage": (player_total_dmg * 100.0).round() / 100.0,
            "damage_in_150av": (damage_in_150av * 100.0).round() / 100.0,
            "peak_150av_damage": {
                "damage": (peak_150_dmg * 100.0).round() / 100.0,
                "start_av": (peak_150_start * 100.0).round() / 100.0,
                "end_av": (peak_150_end * 100.0).round() / 100.0,
            },
            "dpav": (dpav * 100.0).round() / 100.0,
            "downed_count": 0,
            "remaining_hp_share": if summary.victory { 0.0 } else { 1.0 },
            "hits_taken": 0,
            "support_skills": 0,
            "turn_count": turn_cnt.values().sum::<usize>(),
            "ult_count": ult_cnt.values().sum::<usize>(),
            "operable_count": turn_cnt.values().sum::<usize>() + ult_cnt.values().sum::<usize>(),
        },
        "damage_by_owner": dmg_by_owner,
        "hits_by_owner": hits_by_owner,
        "damage_by_type": dmg_by_type,
        "member_summaries": member_summaries,
        "remaining_enemies": remaining_enemies,
        "action_counts": action_counts,
        "ult_counts": ult_counts,
        "extra_counts": extra_counts,
        "followup_counts": followup_counts,
        "actual_actions": team_set
            .iter()
            .map(|n| (n.clone(), crate::llm::format_actual_action_sequence(sim, n)))
            .collect::<BTreeMap<String, String>>(),
        "timeline": timeline,
        "plan": plan.cloned().unwrap_or_else(|| json!({"members": []})),
        "diagnostics": diagnostics,
        "audit": {
            "passed": audit.passed,
            "errors": audit.error_count,
            "warnings": audit.warning_count,
            "notices": audit.notice_count,
        },
    })
}

fn resolve_log_input_path(
    repo_root: &Path,
    body: &Value,
    prefix: &str,
) -> Result<(PathBuf, Option<PathBuf>, String), (u16, String)> {
    if let Some(sf) = body.get("sample_file").and_then(Value::as_str) {
        let safe_name = Path::new(sf)
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| (400, "未提供有效的样本文件名。".to_string()))?;
        let candidate = repo_root.join("battle_logs").join(safe_name);
        if candidate.is_file() {
            return Ok((candidate, None, safe_name.to_string()));
        }
        if let Some(gc) = find_golden_case(safe_name) {
            return Ok((
                repo_root.join("battle_logs").join(gc.log_file),
                None,
                gc.log_file.to_string(),
            ));
        }
        return Err((404, format!("未找到样本日志: {safe_name}")));
    }
    if let Some(log_text) = body.get("log_text").and_then(Value::as_str) {
        if log_text.trim().is_empty() {
            return Err((400, "请先提供 V2 日志内容或样本文件名。".to_string()));
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!("{prefix}_{}_{}.jsonl", std::process::id(), ts));
        fs::write(&tmp, log_text).map_err(|e| (500, format!("写入临时日志失败: {e}")))?;
        let fname = body
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("uploaded.jsonl")
            .to_string();
        return Ok((tmp.clone(), Some(tmp), fname));
    }
    Err((400, "请先提供 V2 日志内容或样本文件名。".to_string()))
}

fn handle_logs_analyze(
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> Result<Value, (u16, String)> {
    let (log_path, temp_path, filename) =
        resolve_log_input_path(repo_root, body, "hsr_analyze_upload")?;
    let parsed = parse_v2_log(&log_path);
    if let Some(tp) = temp_path {
        let _ = fs::remove_file(tp);
    }
    let log = parsed.map_err(|e| (400, format!("解析 V2 日志失败: {e}")))?;

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let oracles_opt = hsr_reconcile::extract_full_oracles(&mut loader, &log).ok();

    let mut uid_to_name: FxHashMap<i64, String> = FxHashMap::default();
    for av in &log.pre_battle_team {
        uid_to_name.insert(av.uid, av.name.clone());
    }
    for (uid, name) in &log.meta.lineup_avatar_names {
        uid_to_name.entry(*uid).or_insert_with(|| name.clone());
    }

    let mut pre_battle_team_json = Vec::with_capacity(log.pre_battle_team.len());
    let mut characters_json = Vec::with_capacity(log.pre_battle_team.len());

    for av in &log.pre_battle_team {
        let base_stats = get_avatar_base_stats(
            &mut loader.tables,
            av.uid,
            av.level as i64,
            Some(av.promotion as i64),
        );
        let (base_hp, base_atk, base_def, base_spd, element, path, max_energy, aggro) =
            if let Ok(Some(bs)) = base_stats {
                (
                    bs.base_hp,
                    bs.base_atk,
                    bs.base_def,
                    bs.base_spd,
                    bs.element,
                    bs.path,
                    bs.max_energy,
                    bs.base_aggro,
                )
            } else {
                (
                    av.max_hp,
                    av.attack,
                    av.defence,
                    av.speed,
                    "Unknown".to_string(),
                    "Unknown".to_string(),
                    120.0,
                    100.0,
                )
            };

        let total_hp = if av.max_hp > 0.0 {
            av.max_hp
        } else {
            *av.panel_stats.get("MaxHP").unwrap_or(&base_hp)
        };
        let total_atk = if av.attack > 0.0 {
            av.attack
        } else {
            *av.panel_stats.get("Attack").unwrap_or(&base_atk)
        };
        let total_def = if av.defence > 0.0 {
            av.defence
        } else {
            *av.panel_stats.get("Defence").unwrap_or(&base_def)
        };
        let total_spd = if av.speed > 0.0 {
            av.speed
        } else {
            *av.panel_stats.get("Speed").unwrap_or(&base_spd)
        };

        let relic_sets_pre: Vec<Value> = av
            .relic_sets_raw
            .iter()
            .map(|&(sid, req)| json!({ "set_id": sid, "require_num": req }))
            .collect();
        let relic_sets_card: Vec<Value> = av
            .relic_sets_raw
            .iter()
            .map(|&(sid, req)| {
                let sname = loader.tables.get_relic_set_name(sid);
                json!({ "id": sid, "name": sname, "count": req })
            })
            .collect();

        let resolved_initial_sp = av.initial_sp.or_else(|| {
            oracles_opt
                .as_ref()
                .and_then(|o| o.initial_energies.get(&av.name).copied())
        });

        pre_battle_team_json.push(json!({
            "uid": av.uid,
            "name": av.name,
            "slot": av.slot,
            "level": av.level,
            "promotion": av.promotion,
            "rank": av.rank,
            "enhanced_id": av.enhanced_id,
            "light_cone_id": av.light_cone_id,
            "light_cone_level": av.light_cone_level,
            "light_cone_promotion": av.light_cone_promotion,
            "light_cone_rank": av.light_cone_rank,
            "initial_sp": resolved_initial_sp,
            "max_hp": total_hp,
            "attack": total_atk,
            "defence": total_def,
            "speed": total_spd,
            "crit_rate": av.crit_rate,
            "crit_dmg": av.crit_dmg,
            "break_effect": av.break_effect,
            "energy_regen_rate": av.energy_regen_rate,
            "effect_hit_rate": av.effect_hit_rate,
            "effect_res": av.effect_res,
            "outgoing_healing": av.outgoing_healing,
            "elation": av.elation,
            "panel_stats": av.panel_stats,
            "skill_tree": av.skill_tree,
            "relic_sets": relic_sets_pre,
        }));

        characters_json.push(json!({
            "uid": av.uid,
            "slot": av.slot,
            "name": av.name,
            "element": element,
            "element_cn": hsr_data::excel::element_cn(&element),
            "path": path,
            "path_cn": hsr_data::excel::path_cn(&path),
            "rarity": 5,
            "level": av.level,
            "promotion": av.promotion,
            "eidolon": av.rank,
            "enhanced": av.enhanced_id > 0,
            "max_energy": max_energy,
            "initial_energy": resolved_initial_sp.unwrap_or(max_energy * 0.5),
            "aggro": aggro,
            "light_cone": if av.light_cone_id > 0 {
                let lc_name = loader.tables.get_equipment_name(av.light_cone_id);
                Some(json!({
                    "id": av.light_cone_id,
                    "name": lc_name,
                    "rank": av.light_cone_rank,
                    "level": av.light_cone_level,
                    "path": path,
                    "rarity": 5,
                }))
            } else {
                None
            },
            "relic_sets": relic_sets_card,
            "stats": {
                "hp": { "total": total_hp, "base": base_hp, "bonus": (total_hp - base_hp).max(0.0) },
                "atk": { "total": total_atk, "base": base_atk, "bonus": (total_atk - base_atk).max(0.0) },
                "def": { "total": total_def, "base": base_def, "bonus": (total_def - base_def).max(0.0) },
                "spd": { "total": total_spd, "base": base_spd, "bonus": (total_spd - base_spd).max(0.0) },
                "crit_rate": av.crit_rate,
                "crit_dmg": av.crit_dmg,
                "break_effect": av.break_effect,
                "err": av.energy_regen_rate,
                "ehr": av.effect_hit_rate,
                "res": av.effect_res,
                "outgoing_healing": av.outgoing_healing,
                "elation": av.elation,
                "dmg_boost": 0.0,
                "elem_dmg_boost": 0.0,
            },
            "db_match": null,
        }));
    }

    let mut dmg_by_action: FxHashMap<i64, f64> = FxHashMap::default();
    let mut dmg_by_owner: BTreeMap<String, f64> = BTreeMap::new();
    let mut dmg_by_type: BTreeMap<String, f64> = BTreeMap::new();
    for d in &log.damages {
        if !d.battle_started || d.attacker_team == "Enemy" {
            continue;
        }
        *dmg_by_action.entry(d.action_id).or_insert(0.0) += d.damage;
        let owner_uid = if d.attacker_is_servant && d.attacker_summoner_uid > 0 {
            d.attacker_summoner_uid
        } else {
            d.attacker_uid
        };
        let owner_name = uid_to_name
            .get(&owner_uid)
            .cloned()
            .unwrap_or_else(|| format!("UID_{owner_uid}"));
        *dmg_by_owner.entry(owner_name).or_insert(0.0) += d.damage;
        let dtype = if d.dmg_type.is_empty() {
            "Normal".to_string()
        } else {
            d.dmg_type.clone()
        };
        *dmg_by_type.entry(dtype).or_insert(0.0) += d.damage;
    }

    let mut turn_cnt: BTreeMap<String, usize> = BTreeMap::new();
    let mut ult_cnt: BTreeMap<String, usize> = BTreeMap::new();
    let mut basic_cnt: BTreeMap<String, usize> = BTreeMap::new();
    let mut skill_cnt: BTreeMap<String, usize> = BTreeMap::new();
    let mut ally_tgt_cnt: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let ally_name_set: FxHashSet<String> =
        log.pre_battle_team.iter().map(|a| a.name.clone()).collect();
    let mut timeline = Vec::new();

    for (idx, su) in log
        .skill_uses
        .iter()
        .filter(|s| s.battle_started)
        .enumerate()
    {
        let is_enemy = su.actor_team == "Enemy" || su.caster_team == "Enemy";
        let is_ult = su.skill_type == "Ultra";
        let is_system = su.caster_entity_type == "BattleEvent";
        let side = if is_system {
            "system"
        } else if is_enemy {
            "enemy"
        } else {
            "ally"
        };
        let actor_name = if !su.caster_name.is_empty() {
            su.caster_name.clone()
        } else if let Some(n) = uid_to_name.get(&su.actor_uid) {
            n.clone()
        } else {
            format!("UID_{}", su.actor_uid)
        };

        let mut t_idx = None;
        let mut u_idx = None;
        if side == "ally" && !su.actor_is_servant {
            if is_ult {
                let c = ult_cnt.entry(actor_name.clone()).or_insert(0);
                *c += 1;
                u_idx = Some(*c);
            } else if matches!(su.skill_type.as_str(), "Normal" | "BPSkill") {
                let c = turn_cnt.entry(actor_name.clone()).or_insert(0);
                *c += 1;
                t_idx = Some(*c);
                if su.skill_type == "Normal" {
                    *basic_cnt.entry(actor_name.clone()).or_insert(0) += 1;
                } else {
                    *skill_cnt.entry(actor_name.clone()).or_insert(0) += 1;
                }
            }
        }
        let operable = side == "ally" && (t_idx.is_some() || u_idx.is_some());
        let cycle = if su.av <= 150.0 {
            0
        } else {
            ((su.av - 150.0) / 100.0).floor() as i32 + 1
        };
        let dmg = dmg_by_action.get(&su.action_id).copied().unwrap_or(0.0);
        let targets: Vec<String> = su.targets.iter().map(|t| t.name.clone()).collect();
        if side == "ally"
            && !su.actor_is_servant
            && matches!(su.skill_type.as_str(), "BPSkill" | "Ultra")
            && targets.len() == 1
        {
            let tgt = &targets[0];
            if ally_name_set.contains(tgt) && tgt != &actor_name {
                *ally_tgt_cnt
                    .entry(actor_name.clone())
                    .or_default()
                    .entry(tgt.clone())
                    .or_insert(0) += 1;
            }
        }

        timeline.push(json!({
            "seq": idx + 1,
            "av": (su.av * 100.0).round() / 100.0,
            "cycle": cycle,
            "wave": 1,
            "side": side,
            "actor": actor_name,
            "actor_uid": su.actor_uid,
            "is_enemy": is_enemy,
            "is_ult": is_ult,
            "is_aha": false,
            "is_extra": false,
            "is_followup": side == "ally" && !operable,
            "operable": operable,
            "action_type": su.skill_type,
            "skill_id": su.skill_config_id,
            "skill_name": su.skill_name,
            "targets": targets,
            "target_scope": "",
            "damage": (dmg * 100.0).round() / 100.0,
            "damage_by_type": {},
            "damage_by_target": {},
            "turn_index_for_actor": t_idx,
            "ult_index_for_actor": u_idx,
            "sp_after": null,
            "sp_delta": 0,
            "energy_changes": [],
            "heal_total": 0.0,
            "shield_total": 0.0,
            "state_after": null,
            "note": "",
        }));
    }

    let member_plans: Vec<Value> = log
        .pre_battle_team
        .iter()
        .map(|av| {
            let sk = *skill_cnt.get(&av.name).unwrap_or(&0);
            let ba = *basic_cnt.get(&av.name).unwrap_or(&0);
            let rotation = if sk == 0 && ba > 0 {
                "basic"
            } else if ba == 0 {
                "skill"
            } else if ba >= sk * 2 {
                "skill-every-3"
            } else {
                "skill-every-2"
            };
            let default_target = ally_tgt_cnt.get(&av.name).and_then(|m| {
                m.iter()
                    .max_by_key(|(_, c)| *c)
                    .map(|(k, _)| k.clone())
            });
            json!({
                "member": av.name,
                "rotation": rotation,
                "default_target": default_target,
                "actions": {},
                "targets": {},
                "auto_ult": true,
            })
        })
        .collect();

    let total_dmg: f64 = dmg_by_owner.values().sum();
    let challenge_mode = loader.tables.detect_challenge_mode(log.meta.stage_id);
    let final_av = log.meta.final_av;
    let final_cycle = cycle_for_mode(final_av, &challenge_mode);
    let dpav = if final_av > 1e-6 {
        total_dmg / final_av
    } else {
        total_dmg
    };

    let team_names: Vec<String> = log.pre_battle_team.iter().map(|a| a.name.clone()).collect();
    let technique_users = if let Some(ref o) = oracles_opt {
        o.technique_users.clone()
    } else if log.meta.has_explicit_technique_users {
        log.meta.technique_users.clone()
    } else {
        team_names.clone()
    };
    let extra_maze_buff_ids = if let Some(ref o) = oracles_opt {
        o.auto_extra_maze_buff_ids.clone()
    } else {
        log.meta.maze_buff_ids.clone()
    };
    let team_leader = oracles_opt.as_ref().and_then(|o| o.team_leader.clone());
    let entry_element = oracles_opt
        .as_ref()
        .and_then(|o| o.entry_element.clone())
        .or_else(|| log.meta.entry_element.clone());
    let entry_toughness = oracles_opt
        .as_ref()
        .and_then(|o| o.entry_toughness)
        .or(log.meta.entry_toughness)
        .unwrap_or(20.0);

    Ok(json!({
        "meta": {
            "filename": filename,
            "stage_id": log.meta.stage_id,
            "stage_name": format!("关卡 {}", log.meta.stage_id),
            "challenge_mode": challenge_mode,
            "challenge_mode_label": challenge_mode_label(&challenge_mode),
            "scoring_mode": "anomaly_av",
            "scoring_mode_label": "总伤 / AV",
            "maze_buff_ids": log.meta.maze_buff_ids,
            "extra_maze_buff_ids": extra_maze_buff_ids,
            "team_leader": team_leader,
            "entry_element": entry_element,
            "entry_toughness": entry_toughness,
            "wave_count": log.meta.max_waves,
            "max_cycles": log.meta.max_cycles,
            "final_av": (final_av * 100.0).round() / 100.0,
            "final_cycle": final_cycle,
            "moc_cycles": final_cycle,
            "global_cycle": final_cycle,
            "final_wave_av": (final_av * 100.0).round() / 100.0,
            "wave_avs": [],
            "final_wave": log.meta.max_waves.max(1),
            "cleared": true,
            "team_wiped": false,
            "total_damage": (total_dmg * 100.0).round() / 100.0,
            "dpav": (dpav * 100.0).round() / 100.0,
            "turn_count": turn_cnt.values().sum::<usize>(),
            "ult_count": ult_cnt.values().sum::<usize>(),
            "operable_count": turn_cnt.values().sum::<usize>() + ult_cnt.values().sum::<usize>(),
            "technique_users": technique_users,
        },
        "pre_battle_team": pre_battle_team_json,
        "characters": characters_json,
        "timeline": timeline,
        "damage_by_owner": dmg_by_owner,
        "damage_by_type": dmg_by_type,
        "inferred_plan": {
            "aim": "clear",
            "members": member_plans,
        },
        "diagnostics": [],
        "source_kind": "log",
    }))
}

fn send_sse_event(stream: &mut TcpStream, event: &str, data: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
    let frame = format!("event: {event}\ndata: {payload}\n\n");
    stream.write_all(frame.as_bytes())?;
    stream.flush()
}

fn policy_to_rotation_label(pol: &str) -> &str {
    match pol {
        "E" => "skill",
        "A" => "basic",
        "EA" => "skill-every-2",
        "EAA" => "skill-every-3",
        "AE" => "basic-every-2",
        other => other,
    }
}

fn plan_from_policies(policies: &[(String, String)], aim: &str) -> Value {
    let members: Vec<Value> = policies
        .iter()
        .map(|(name, pol)| {
            json!({
                "member": name,
                "rotation": policy_to_rotation_label(pol),
                "actions": {},
                "targets": {},
                "auto_ult": true,
            })
        })
        .collect();
    json!({
        "aim": aim,
        "members": members,
    })
}

fn metrics_to_outcome(m: &RolloutMetrics) -> Value {
    json!({
        "cleared": m.victory,
        "downed_count": if m.defeat { 1 } else { 0 },
        "final_av": (m.final_av * 100.0).round() / 100.0,
        "final_cycle": m.final_cycle,
        "moc_cycles": m.final_cycle,
        "final_wave_av": (m.final_av * 100.0).round() / 100.0,
        "wave_avs": [],
        "scoring_mode": "anomaly_av",
        "remaining_hp_share": if m.victory { 0.0 } else { 1.0 },
        "total_damage": (m.player_damage * 100.0).round() / 100.0,
        "hits_taken": 0,
        "support_skills": 0,
        "override_count": 0,
    })
}

fn handle_optimize_sse(
    stream: &mut TcpStream,
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> std::io::Result<()> {
    let header = "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization\r\n\
         Connection: close\r\n\r\n";
    stream.write_all(header.as_bytes())?;
    stream.flush()?;

    let t0 = Instant::now();
    let stage_id = match body.get("stage_id").and_then(Value::as_i64) {
        Some(id) => id,
        None => {
            return send_sse_event(stream, "error", &json!({ "detail": "缺少 stage_id 参数。" }))
        }
    };
    let plan = body.get("plan");
    let team = match parse_pre_battle_team_from_json(body, plan) {
        Ok(t) => t,
        Err(e) => {
            return send_sse_event(
                stream,
                "error",
                &json!({ "detail": format!("优化参数无效: {e}") }),
            )
        }
    };
    let team_names: Vec<String> = team.iter().map(|m| m.name.clone()).collect();
    let baseline_policies: Vec<(String, String)> = team
        .iter()
        .map(|m| (m.name.clone(), m.policy.clone()))
        .collect();
    let technique_users: Vec<String> = body
        .get("technique_users")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| team_names.clone());
    let extra_maze_buff_ids: Vec<i64> = body
        .get("extra_maze_buff_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let crit_mode = match body
        .get("crit_mode")
        .and_then(Value::as_str)
        .unwrap_or("expected")
        .to_ascii_lowercase()
        .as_str()
    {
        "always" => CritMode::Always,
        "never" => CritMode::Never,
        _ => CritMode::Expected,
    };
    let av_budget = body
        .get("av_budget")
        .and_then(Value::as_f64)
        .unwrap_or(450.0);
    let max_steps = body
        .get("max_steps")
        .and_then(Value::as_u64)
        .unwrap_or(220) as usize;
    let aim = plan
        .and_then(|p| p.get("aim"))
        .and_then(Value::as_str)
        .unwrap_or("clear");

    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let sp_obj = body.get("search_params");
    let workers_req = sp_obj
        .and_then(|sp| sp.get("workers"))
        .and_then(Value::as_u64)
        .map(|w| w as usize)
        .unwrap_or_else(|| ((cpu_count * 3) / 4).clamp(1, cpu_count));
    let workers = workers_req.clamp(1, cpu_count.max(1));
    let beam_seeds = sp_obj
        .and_then(|sp| sp.get("beam_seeds"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(3)
        .clamp(1, 16);
    let beam_width = sp_obj
        .and_then(|sp| sp.get("beam_width"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(8)
        .clamp(1, 32);
    let max_windows = sp_obj
        .and_then(|sp| sp.get("max_windows"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(24)
        .clamp(4, 64);
    let mut candidates: Vec<String> = sp_obj
        .and_then(|sp| sp.get("policies"))
        .and_then(Value::as_array)
        .map(|arr| {
            let mut out = Vec::new();
            for item in arr {
                if let Some(raw) = item.as_str() {
                    if let Ok(norm) = crate::freerun::normalize_policy(raw) {
                        if !out.contains(&norm) {
                            out.push(norm);
                        }
                    }
                }
            }
            out
        })
        .unwrap_or_default();
    if candidates.is_empty() {
        candidates = vec![
            "E".to_string(),
            "EA".to_string(),
            "EAA".to_string(),
            "EEA".to_string(),
            "A".to_string(),
        ];
    }

    send_sse_event(
        stream,
        "progress",
        &json!({
            "phase": "init",
            "progress": 0.05,
            "message": "正在构建纯 Rust 战斗快照...",
            "workers_used": workers,
        }),
    )?;

    let spec = BattleSetupSpec {
        stage_id,
        team,
        technique_users,
        extra_maze_buff_ids,
        initial_sp: 3,
        initial_energies: FxHashMap::default(),
        override_initial_hps: FxHashMap::default(),
        auto_ult: true,
        crit_mode: Some(crit_mode),
        team_leader: body
            .get("team_leader")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_element: body
            .get("entry_element")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_toughness: body.get("entry_toughness").and_then(Value::as_f64),
        defer_opening_drain: false,
    };

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let challenge_mode = loader.tables.detect_challenge_mode(stage_id);
    let base_sim = match build_battle(&mut loader, &spec) {
        Ok(s) => s,
        Err(e) => {
            return send_sse_event(
                stream,
                "error",
                &json!({ "detail": format!("构建战斗失败: {e}") }),
            )
        }
    };

    let mut base_run = base_sim.clone();
    let base_summary = match base_run.run_until_av(av_budget, max_steps) {
        Ok(s) => s,
        Err(e) => {
            return send_sse_event(
                stream,
                "error",
                &json!({ "detail": format!("基线仿真失败: {e}") }),
            )
        }
    };
    let baseline_plan_json = plan_from_policies(&baseline_policies, aim);
    let baseline_resp = build_simulate_response(
        &base_run,
        &base_summary,
        stage_id,
        &challenge_mode,
        Some(&baseline_plan_json),
    );
    let baseline_dmg: f64 = baseline_resp["meta"]["total_damage"].as_f64().unwrap_or(0.0);
    let baseline_metrics = RolloutMetrics {
        policies: baseline_policies.clone(),
        victory: base_summary.victory,
        defeat: base_summary.defeat,
        final_av: base_summary.final_av,
        final_cycle: cycle_for_mode(base_summary.final_av, &challenge_mode),
        final_wave: base_summary.final_wave,
        wave_clear_avs: Vec::new(),
        remaining_enemy_hp_ratio: if base_summary.victory { 0.0 } else { 1.0 },
        total_turns: base_summary.total_turns,
        total_actions: base_summary.total_actions,
        ult_count: baseline_resp["meta"]["ult_count"].as_u64().unwrap_or(0) as usize,
        player_damage: baseline_dmg,
        player_hits: 0,
        total_damage: base_summary.total_damage,
        dpav100: if base_summary.final_av > 1e-6 {
            baseline_dmg / base_summary.final_av * 100.0
        } else {
            baseline_dmg
        },
        by_actor_damage: BTreeMap::new(),
        elapsed_ms: 0.0,
    };

    let mut grid = generate_policy_grid(&team_names, &candidates, &BTreeMap::new());
    // Stratify / deterministically shuffle grid so early rollouts explore all 4 characters &
    // all policies instead of locking slot 0 to "E" for the first 343 combinations.
    grid.sort_by_key(|row| {
        if *row == baseline_policies {
            return 0u64;
        }
        let mut h: u64 = 0xcbf29ce484222325;
        for (n, p) in row {
            for b in n.as_bytes().iter().chain(b"=").chain(p.as_bytes()).chain(b"|") {
                h ^= *b as u64;
                h = h.wrapping_mul(0x100000001b3);
            }
        }
        h.max(1)
    });
    let total_combos = grid.len();
    let n_jobs = workers.min(total_combos.max(1)).max(1);

    send_sse_event(
        stream,
        "progress",
        &json!({
            "phase": "search",
            "progress": 0.2,
            "message": format!("正在并行搜索 {total_combos} 组轮转策略 ({n_jobs} 线程)..."),
            "workers_used": n_jobs,
            "evaluations": 0,
        }),
    )?;

    let next_idx = Mutex::new(0usize);
    let results: Mutex<Vec<RolloutMetrics>> = Mutex::new(Vec::with_capacity(total_combos));
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let completed = std::sync::atomic::AtomicUsize::new(0);
    let early_stops = std::sync::atomic::AtomicUsize::new(0);
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let best_so_far: Mutex<RolloutMetrics> = Mutex::new(baseline_metrics.clone());
    let keep_k = beam_seeds.max(1);
    let init_cutoff = if keep_k <= 1 && baseline_metrics.victory {
        (baseline_metrics.final_av + 0.05).min(av_budget)
    } else {
        av_budget
    };
    let cutoff_av_bits = std::sync::atomic::AtomicU64::new(init_cutoff.to_bits());
    let top_victory_avs: Mutex<Vec<f64>> = Mutex::new(if baseline_metrics.victory {
        vec![baseline_metrics.final_av]
    } else {
        Vec::new()
    });
    let stream_mtx: Mutex<&mut TcpStream> = Mutex::new(stream);
    let last_emit: Mutex<Instant> = Mutex::new(Instant::now());

    std::thread::scope(|s| {
        for _ in 0..n_jobs {
            let next_idx = &next_idx;
            let results = &results;
            let first_err = &first_err;
            let completed = &completed;
            let early_stops = &early_stops;
            let cancelled = &cancelled;
            let best_so_far = &best_so_far;
            let cutoff_av_bits = &cutoff_av_bits;
            let top_victory_avs = &top_victory_avs;
            let stream_mtx = &stream_mtx;
            let last_emit = &last_emit;
            let grid = &grid;
            let cm_ref = challenge_mode.as_str();
            let worker_base = base_sim.clone();
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, move || loop {
                    if cancelled.load(std::sync::atomic::Ordering::Relaxed)
                        || first_err.lock().unwrap().is_some()
                    {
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
                    let t_sim = Instant::now();
                    let mut sim = worker_base.clone();
                    for (name, pol) in &grid[idx] {
                        if let Some(e) = sim.world.get_entity_mut(name) {
                            e.policy = pol.clone();
                            e.policy_index = 0;
                        }
                    }
                    let dyn_av_budget = f64::from_bits(
                        cutoff_av_bits.load(std::sync::atomic::Ordering::Relaxed),
                    )
                    .min(av_budget);
                    match sim.run_until_av(dyn_av_budget, max_steps) {
                        Ok(sum) => {
                            if sum.victory {
                                let mut tv = top_victory_avs.lock().unwrap();
                                tv.push(sum.final_av);
                                tv.sort_by(|a, b| a.total_cmp(b));
                                if tv.len() > keep_k {
                                    tv.truncate(keep_k);
                                }
                                if tv.len() >= keep_k {
                                    let new_cut = (tv[keep_k - 1] + 0.05).min(av_budget);
                                    let prev = f64::from_bits(
                                        cutoff_av_bits.load(std::sync::atomic::Ordering::Relaxed),
                                    );
                                    if new_cut < prev {
                                        cutoff_av_bits.store(
                                            new_cut.to_bits(),
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                }
                            } else if dyn_av_budget < av_budget - 1e-6 {
                                early_stops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            let mut m = crate::freerun::collect_metrics(
                                &sim,
                                &sum,
                                grid[idx].clone(),
                                t_sim.elapsed().as_secs_f64() * 1000.0,
                            );
                            m.final_cycle = cycle_for_mode(sum.final_av, cm_ref);
                            m.by_actor_damage.clear();
                            {
                                let mut bg = best_so_far.lock().unwrap();
                                if compare_rollouts_desc(&m, &bg) == std::cmp::Ordering::Less {
                                    *bg = m.clone();
                                }
                            }
                            results.lock().unwrap().push(m);
                            let done =
                                completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                            let should_emit = done == total_combos || {
                                if let Ok(mut lg) = last_emit.try_lock() {
                                    if lg.elapsed().as_millis() >= 250 {
                                        *lg = Instant::now();
                                        true
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            };
                            if should_emit {
                                let elapsed = t0.elapsed().as_secs_f64();
                                let rate = if elapsed > 1e-3 {
                                    done as f64 / elapsed
                                } else {
                                    0.0
                                };
                                let prog = 0.15 + 0.52 * (done as f64 / total_combos.max(1) as f64);
                                let best_snap = best_so_far.lock().unwrap().clone();
                                let ev = json!({
                                    "phase": "search",
                                    "progress": (prog * 1000.0).round() / 1000.0,
                                    "message": format!(
                                        "轮转网格并行搜索: {done}/{total_combos} ({rate:.1} 局/s)..."
                                    ),
                                    "evaluations": done,
                                    "early_stops": early_stops.load(std::sync::atomic::Ordering::Relaxed),
                                    "workers_used": n_jobs,
                                    "elapsed_s": (elapsed * 10.0).round() / 10.0,
                                    "best": {
                                        "cleared": best_snap.victory,
                                        "final_cycle": best_snap.final_cycle,
                                        "final_av": (best_snap.final_av * 100.0).round() / 100.0,
                                        "total_damage": (best_snap.player_damage * 100.0).round() / 100.0,
                                        "downed_count": if best_snap.defeat { 1 } else { 0 },
                                        "override_count": 0,
                                    },
                                });
                                if let Ok(mut sg) = stream_mtx.lock() {
                                    if send_sse_event(&mut sg, "progress", &ev).is_err() {
                                        cancelled
                                            .store(true, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                            }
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
                .expect("spawn optimize worker");
        }
    });

    if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }

    if let Some(e) = first_err.into_inner().unwrap() {
        return send_sse_event(
            stream,
            "error",
            &json!({ "detail": format!("并行搜索失败: {e}") }),
        );
    }

    let mut ranked = results.into_inner().unwrap();
    ranked.sort_by(compare_rollouts_desc);
    let mut best = ranked.first().cloned().unwrap_or_else(|| baseline_metrics.clone());
    let mut total_evals = ranked.len();

    let seed_count = beam_seeds.min(ranked.len().max(1));
    let srv_priors = crate::beam::SolverPriors::from_setup(&spec);
    let srv_profile = std::sync::Arc::new(crate::solver::detect_profiles_with_priors(
        &base_sim,
        Some(&srv_priors),
    ));
    let beam_cfg = crate::beam::BeamConfig {
        beam_width,
        max_windows,
        av_budget,
        max_turns: max_steps,
        workers: n_jobs,
        priors: srv_priors,
        profile: srv_profile,
    };

    let mut beam_hold_diffs: Vec<Value> = Vec::new();
    let mut joint_target_diffs: Vec<Value> = Vec::new();
    let mut best_beam_decisions: Vec<crate::beam::UltDecision> = Vec::new();
    let mut best_beam_pair: Option<(TurnSimulator, hsr_kernel::simulator::BattleSummary)> = None;
    let mut beam_cancelled = false;

    // Phase 1.5: Fast joint FriendSelect support-target sweep BEFORE Beam Search.
    let mut targeted_base_sim = base_sim.clone();
    if let Ok(js) = crate::beam::sweep_joint_ally_targets(
        &base_sim,
        &best.policies,
        &best,
        &beam_cfg,
    ) {
        total_evals += js.evaluations;
        if !js.best_targets.is_empty() {
            best = js.best_metrics;
            best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
            for (sup, ally) in &js.best_targets {
                if let Some(e) = targeted_base_sim.world.get_entity_mut(sup) {
                    e.default_ally_target = Some(ally.clone());
                }
                joint_target_diffs.push(json!({
                    "member": sup,
                    "field": "ally_target",
                    "label": format!("{sup} 默认单体目标"),
                    "before": "默认目标",
                    "after": format!("指向 {ally}"),
                    "kind": "changed",
                }));
            }
        }
    }
    // Phase 1.6: Fast enemy target focus sweep (global + per-wave + per-actor).
    if let Ok(es) = crate::beam::sweep_enemy_target_policy(
        &targeted_base_sim,
        &best.policies,
        &best,
        &beam_cfg,
    ) {
        total_evals += es.evaluations;
        if es.has_changes() {
            best = es.best_metrics.clone();
            best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
            crate::beam::apply_enemy_target_sweep(&mut targeted_base_sim, &es);
            joint_target_diffs.push(json!({
                "member": "全队",
                "field": "aim",
                "label": "敌方集火策略",
                "before": "boss",
                "after": es.describe(),
                "kind": "changed",
            }));
        }
    }

    for s_idx in 0..seed_count {
        if beam_cancelled {
            break;
        }
        let seed_pol = ranked
            .get(s_idx)
            .map(|m| m.policies.clone())
            .unwrap_or_else(|| best.policies.clone());
        let seed_base_frac = 0.68 + 0.28 * ((s_idx as f64) / (seed_count.max(1) as f64));
        let seed_span = 0.28 / (seed_count.max(1) as f64);
        let cm_str = challenge_mode.as_str();
        let best_before_seed = best.clone();

        let mut on_win = |win_idx: usize, win_max: usize, b_evals: usize, cur_best: &RolloutMetrics| -> bool {
            let live_best = if compare_rollouts_desc(cur_best, &best_before_seed)
                == std::cmp::Ordering::Less
            {
                cur_best
            } else {
                &best_before_seed
            };
            let frac = seed_base_frac + seed_span * ((win_idx as f64) / (win_max.max(1) as f64));
            let elapsed = t0.elapsed().as_secs_f64();
            let ev = json!({
                "phase": "beam",
                "progress": (frac * 1000.0).round() / 1000.0,
                "message": format!(
                    "大招时机 Beam Search（种子 {}/{seed_count} · 窗口 {win_idx}/{win_max}）...",
                    s_idx + 1
                ),
                "evaluations": total_evals + b_evals,
                "workers_used": n_jobs,
                "elapsed_s": (elapsed * 10.0).round() / 10.0,
                "best": {
                    "cleared": live_best.victory,
                    "final_cycle": cycle_for_mode(live_best.final_av, cm_str),
                    "final_av": (live_best.final_av * 100.0).round() / 100.0,
                    "total_damage": (live_best.player_damage * 100.0).round() / 100.0,
                    "downed_count": if live_best.defeat { 1 } else { 0 },
                    "override_count": 0,
                },
            });
            if send_sse_event(stream, "progress", &ev).is_err() {
                beam_cancelled = true;
                return false;
            }
            true
        };

        if let Ok(bres) = crate::beam::beam_search_ult_timing_with_progress(
            &targeted_base_sim,
            seed_pol,
            &beam_cfg,
            Some(&mut on_win),
        ) {
            total_evals += bres.evaluations;
            if compare_rollouts_desc(&bres.best_metrics, &best) == std::cmp::Ordering::Less
                || best_beam_pair.is_none()
                    && compare_rollouts_desc(&bres.best_metrics, &best)
                        == std::cmp::Ordering::Equal
            {
                best = bres.best_metrics;
                best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
                beam_hold_diffs.clear();
                for d in &bres.best_decisions {
                    if d.choice == crate::beam::UltChoice::Hold {
                        beam_hold_diffs.push(json!({
                            "member": d.actor,
                            "field": "ult_timing",
                            "label": format!("{} 大招延后 (W{} AV {:.1})", d.actor, d.wave, d.av),
                            "before": "满能即开",
                            "after": "延后至下一窗口",
                            "kind": "changed",
                        }));
                    } else if let Some(ref tgt) = d.target {
                        beam_hold_diffs.push(json!({
                            "member": d.actor,
                            "field": "ult_target",
                            "label": format!("{} 大招目标 (W{} AV {:.1})", d.actor, d.wave, d.av),
                            "before": "默认目标",
                            "after": format!("指向 {tgt}"),
                            "kind": "changed",
                        }));
                    }
                }
                best_beam_decisions = bres.best_decisions.clone();
                best_beam_pair = Some((bres.best_sim, bres.best_summary));
            }
        }
    }

    if beam_cancelled {
        return Ok(());
    }

    let (mut opt_sim, mut opt_summary) = match best_beam_pair {
        Some(pair) => pair,
        None => {
            let mut sim = targeted_base_sim.clone();
            for (name, pol) in &best.policies {
                if let Some(e) = sim.world.get_entity_mut(name) {
                    e.policy = pol.clone();
                    e.policy_index = 0;
                }
            }
            let sum = match sim.run_until_av(av_budget, max_steps) {
                Ok(s) => s,
                Err(e) => {
                    return send_sse_event(
                        stream,
                        "error",
                        &json!({ "detail": format!("复现最优轴失败: {e}") }),
                    )
                }
            };
            (sim, sum)
        }
    };

    // Phase 3: Per-action E <-> A local refinement (coordinate descent on the winning line).
    let _ = send_sse_event(
        stream,
        "progress",
        &json!({
            "phase": "refine",
            "progress": 0.96,
            "message": "逐动战技/普攻局部精炼 (E↔A 坐标微调)...",
            "evaluations": total_evals,
            "workers_used": n_jobs,
            "elapsed_s": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "best": {
                "cleared": best.victory,
                "final_cycle": cycle_for_mode(best.final_av, &challenge_mode),
                "final_av": (best.final_av * 100.0).round() / 100.0,
                "total_damage": (best.player_damage * 100.0).round() / 100.0,
                "downed_count": if best.defeat { 1 } else { 0 },
                "override_count": beam_hold_diffs.len(),
            },
        }),
    );
    if let Ok(rres) = crate::beam::refine_per_action_ea(
        &targeted_base_sim,
        &best.policies,
        &best_beam_decisions,
        (best.clone(), opt_summary.clone(), opt_sim.clone()),
        &beam_cfg,
        2,
    ) {
        total_evals += rres.evaluations;
        if !rres.flips.is_empty() {
            best = rres.best_metrics;
            best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
            opt_sim = rres.best_sim;
            opt_summary = rres.best_summary;
            for fl in &rres.flips {
                beam_hold_diffs.push(json!({
                    "member": fl.actor,
                    "field": "action_override",
                    "label": format!("{} 第{}动微调 (W{} AV {:.1})", fl.actor, fl.turn_idx + 1, fl.wave, fl.av),
                    "before": fl.from,
                    "after": fl.to,
                    "kind": "changed",
                }));
            }
        }
    }

    // Phase 4: Single-ally FriendSelect target refinement (global & per-ult).
    if let Ok(tres) = crate::beam::refine_ally_targets(
        &targeted_base_sim,
        &best.policies,
        &best_beam_decisions,
        (best.clone(), opt_summary.clone(), opt_sim.clone()),
        &beam_cfg,
    ) {
        total_evals += tres.evaluations;
        if !tres.changes.is_empty() {
            best = tres.best_metrics;
            best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
            opt_sim = tres.best_sim;
            opt_summary = tres.best_summary;
            for ch in &tres.changes {
                beam_hold_diffs.push(json!({
                    "member": ch.actor,
                    "field": "ally_target",
                    "label": format!("{} {} (W{} AV {:.1})", ch.actor, ch.scope, ch.wave, ch.av),
                    "before": "默认目标",
                    "after": format!("指向 {}", ch.target),
                    "kind": "changed",
                }));
            }
            // Phase 5: Fast post-target Beam Ult Polish when Phase 4 discovered a better global ally target.
            let global_changes: Vec<(&str, &str)> = tres
                .changes
                .iter()
                .filter(|c| c.scope == "全局单体目标")
                .map(|c| (c.actor.as_str(), c.target.as_str()))
                .collect();
            if !global_changes.is_empty() && !beam_cancelled {
                let mut retargeted_base = targeted_base_sim.clone();
                for (sup, ally) in &global_changes {
                    if let Some(e) = retargeted_base.world.get_entity_mut(sup) {
                        e.default_ally_target = Some((*ally).to_string());
                    }
                }
                let p5_cfg = crate::beam::BeamConfig {
                    beam_width: beam_cfg.beam_width.min(4),
                    max_windows: beam_cfg.max_windows.min(20),
                    av_budget: if best.victory && !beam_cfg.profile.signals.has_infinite_enemy {
                        (best.final_av + 15.0).min(beam_cfg.av_budget)
                    } else {
                        beam_cfg.av_budget
                    },
                    max_turns: beam_cfg.max_turns,
                    workers: beam_cfg.workers,
                    priors: beam_cfg.priors.clone(),
                    profile: beam_cfg.profile.clone(),
                };
                if let Ok(p5) = crate::beam::beam_search_ult_timing(
                    &retargeted_base,
                    best.policies.clone(),
                    &p5_cfg,
                ) {
                    total_evals += p5.evaluations;
                    if compare_rollouts_desc(&p5.best_metrics, &best) == std::cmp::Ordering::Less {
                        best = p5.best_metrics;
                        best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
                        opt_sim = p5.best_sim;
                        opt_summary = p5.best_summary;
                    }
                }
            }
        }
    }

    if !joint_target_diffs.is_empty() {
        beam_hold_diffs.splice(0..0, joint_target_diffs);
    }
    best.final_cycle = cycle_for_mode(best.final_av, &challenge_mode);
    let best_plan_json = plan_from_policies(&best.policies, aim);
    let opt_resp = build_simulate_response(
        &opt_sim,
        &opt_summary,
        stage_id,
        &challenge_mode,
        Some(&best_plan_json),
    );

    let av_delta = ((best.final_av - baseline_metrics.final_av) * 100.0).round() / 100.0;
    let cycle_delta = best.final_cycle - baseline_metrics.final_cycle;
    let damage_delta = ((best.player_damage - baseline_metrics.player_damage) * 100.0).round() / 100.0;
    let improved = compare_rollouts_desc(&best, &baseline_metrics) == std::cmp::Ordering::Less;

    let mut plan_diffs = Vec::new();
    for ((mname, bpol), (_, opol)) in baseline_policies.iter().zip(best.policies.iter()) {
        if bpol != opol {
            plan_diffs.push(json!({
                "member": mname,
                "field": "rotation",
                "label": format!("{mname} 轮转"),
                "before": policy_to_rotation_label(bpol),
                "after": policy_to_rotation_label(opol),
                "kind": "changed",
            }));
        }
    }
    plan_diffs.extend(beam_hold_diffs);

    let elapsed_s = (t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    send_sse_event(
        stream,
        "progress",
        &json!({
            "phase": "finalize",
            "progress": 0.95,
            "message": "正在汇总最优配轴结果...",
            "evaluations": total_evals,
            "workers_used": n_jobs,
            "elapsed_s": elapsed_s,
            "best": {
                "cleared": best.victory,
                "final_cycle": best.final_cycle,
                "final_av": (best.final_av * 100.0).round() / 100.0,
                "total_damage": (best.player_damage * 100.0).round() / 100.0,
                "downed_count": if best.defeat { 1 } else { 0 },
                "override_count": 0,
            }
        }),
    )?;

    let top_candidates: Vec<Value> = ranked
        .iter()
        .take(5)
        .enumerate()
        .map(|(i, m)| {
            json!({
                "phase": "grid",
                "lane": i + 1,
                "outcome": metrics_to_outcome(m),
                "override_count": 0,
                "diff_count": baseline_policies
                    .iter()
                    .zip(m.policies.iter())
                    .filter(|(a, b)| a.1 != b.1)
                    .count(),
            })
        })
        .collect();

    let status_str = if improved { "improved" } else { "unchanged" };
    let headline = if improved {
        format!(
            "找到更优轮转：AV 变化 {av_delta:+.2}，伤害变化 {damage_delta:+.0}"
        )
    } else {
        "当前基准轮转已是网格最优解".to_string()
    };

    send_sse_event(
        stream,
        "result",
        &json!({
            "mode": "local",
            "compare_source": "vm_baseline",
            "challenge_mode": "Other",
            "challenge_mode_label": "常规",
            "scoring_mode": "anomaly_av",
            "scoring_mode_label": "总伤 / AV",
            "baseline": baseline_resp,
            "optimized": opt_resp,
            "baseline_outcome": metrics_to_outcome(&baseline_metrics),
            "vm_baseline_outcome": metrics_to_outcome(&baseline_metrics),
            "optimized_outcome": metrics_to_outcome(&best),
            "baseline_plan": baseline_plan_json,
            "simplified_plan": best_plan_json,
            "best_plan": best_plan_json,
            "plan_diffs": plan_diffs,
            "summary": {
                "status": status_str,
                "headline": headline,
                "detail": format!("纯 Rust 内核已完成 {} 次评估（全队轮转网格 + 终结技时机 Beam Search，耗时 {:.2}s）。", total_evals, elapsed_s),
                "av_delta": av_delta,
                "cycle_delta": cycle_delta,
                "damage_delta": damage_delta,
                "hits_delta": 0,
                "sp_delta": 0,
                "override_delta": 0,
            },
            "top_candidates": top_candidates,
            "reasons": [],
            "stats": {
                "evaluations": total_evals,
                "cache_hits": 0,
                "early_stops": 0,
                "lanes_completed": n_jobs,
                "cancelled": false,
                "workers_used": n_jobs,
                "elapsed_s": elapsed_s,
            },
            "llm_notes": [],
            "llm_error": null,
            "sensitivity": null,
        }),
    )
}

fn handle_export(body: &Value) -> Result<Value, (u16, String)> {
    let fmt = body
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("json")
        .to_ascii_lowercase();
    let payload = body
        .get("payload")
        .filter(|v| v.is_object())
        .ok_or_else(|| (400, "缺少 payload 字段。".to_string()))?;
    let stage_id = payload
        .get("meta")
        .and_then(|m| m.get("stage_id"))
        .and_then(Value::as_i64)
        .map(|s| s.to_string())
        .unwrap_or_else(|| "stage".to_string());

    let (ext, mime, content) = match fmt.as_str() {
        "json" => (
            "json",
            "application/json",
            serde_json::to_string_pretty(payload).unwrap_or_else(|_| "{}".to_string()),
        ),
        "csv" => {
            let mut lines = vec!["seq,av,cycle,wave,side,actor,action_type,skill_name,sp_after,damage".to_string()];
            if let Some(tl) = payload.get("timeline").and_then(Value::as_array) {
                for row in tl {
                    let seq = row.get("seq").and_then(Value::as_u64).unwrap_or(0);
                    let av = row.get("av").and_then(Value::as_f64).unwrap_or(0.0);
                    let cyc = row.get("cycle").and_then(Value::as_i64).unwrap_or(0);
                    let wav = row.get("wave").and_then(Value::as_i64).unwrap_or(0);
                    let side = row.get("side").and_then(Value::as_str).unwrap_or("");
                    let actor = row.get("actor").and_then(Value::as_str).unwrap_or("");
                    let atype = row.get("action_type").and_then(Value::as_str).unwrap_or("");
                    let sname = row.get("skill_name").and_then(Value::as_str).unwrap_or("");
                    let sp = row.get("sp_after").and_then(Value::as_i64).unwrap_or(0);
                    let dmg = row.get("damage").and_then(Value::as_f64).unwrap_or(0.0);
                    lines.push(format!("{seq},{av:.2},{cyc},{wav},{side},{actor},{atype},{sname},{sp},{dmg:.2}"));
                }
            }
            ("csv", "text/csv", lines.join("\n"))
        }
        "md" | "markdown" => {
            let mut lines = vec![
                format!("# Astral Axis Timeline (Stage {stage_id})"),
                String::new(),
                "| # | AV | Cycle | Wave | Actor | Action | Skill | SP | Damage |".to_string(),
                "|---:|---:|---:|---:|---|---|---|---:|---:|".to_string(),
            ];
            if let Some(tl) = payload.get("timeline").and_then(Value::as_array) {
                for row in tl {
                    let seq = row.get("seq").and_then(Value::as_u64).unwrap_or(0);
                    let av = row.get("av").and_then(Value::as_f64).unwrap_or(0.0);
                    let cyc = row.get("cycle").and_then(Value::as_i64).unwrap_or(0);
                    let wav = row.get("wave").and_then(Value::as_i64).unwrap_or(0);
                    let actor = row.get("actor").and_then(Value::as_str).unwrap_or("");
                    let atype = row.get("action_type").and_then(Value::as_str).unwrap_or("");
                    let sname = row.get("skill_name").and_then(Value::as_str).unwrap_or("");
                    let sp = row.get("sp_after").and_then(Value::as_i64).unwrap_or(0);
                    let dmg = row.get("damage").and_then(Value::as_f64).unwrap_or(0.0);
                    lines.push(format!("| {seq} | {av:.2} | {cyc} | {wav} | {actor} | {atype} | {sname} | {sp} | {dmg:.0} |"));
                }
            }
            ("md", "text/markdown", lines.join("\n"))
        }
        other => return Err((400, format!("不支持的导出格式: {other}"))),
    };

    Ok(json!({
        "format": fmt,
        "filename": format!("astral_axis_{stage_id}.{ext}"),
        "mime": mime,
        "content": content,
    }))
}

fn serve_static(stream: &mut TcpStream, repo_root: &Path, req_path: &str) -> std::io::Result<()> {
    let dist_dir = repo_root.join("web").join("dist");
    if !dist_dir.is_dir() {
        return send_error(
            stream,
            404,
            "web/dist not built; run Vite dev server or build frontend first",
        );
    }
    let rel = req_path.trim_start_matches('/');
    let candidate = if rel.is_empty() {
        dist_dir.join("index.html")
    } else {
        dist_dir.join(rel)
    };
    let target = if candidate.is_file() {
        candidate
    } else {
        dist_dir.join("index.html")
    };
    let Ok(canon_dist) = fs::canonicalize(&dist_dir) else {
        return send_error(stream, 404, "web/dist missing");
    };
    let Ok(canon_target) = fs::canonicalize(&target) else {
        return send_error(stream, 404, "asset not found");
    };
    if !canon_target.starts_with(&canon_dist) {
        return send_error(stream, 404, "forbidden");
    }
    match fs::read(&canon_target) {
        Ok(bytes) => write_http_response(stream, 200, guess_mime(&canon_target), &bytes),
        Err(e) => send_error(stream, 500, &format!("read static asset: {e}")),
    }
}

fn round2(val: f64) -> f64 {
    if val.is_finite() {
        (val * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn round1(val: f64) -> f64 {
    if val.is_finite() {
        (val * 10.0).round() / 10.0
    } else {
        0.0
    }
}

fn sim_cycle_from_av(av: f64) -> i32 {
    if av <= 150.0 {
        0
    } else {
        ((av - 150.0 - 1e-6) / 100.0).floor() as i32 + 1
    }
}

fn sim_player_damage(sim: &TurnSimulator) -> f64 {
    let mut non_player: FxHashSet<&str> = FxHashSet::default();
    for e in &sim.world.entities {
        if e.is_enemy || e.is_countdown {
            non_player.insert(e.name.as_str());
        }
    }
    sim.world
        .damage_log
        .iter()
        .filter(|rec| !non_player.contains(rec.attacker_id.as_str()))
        .map(|rec| rec.breakdown.final_damage)
        .sum()
}

fn manual_has_living_side(sim: &TurnSimulator, is_enemy: bool) -> bool {
    sim.world.entities.iter().any(|e| {
        e.is_enemy == is_enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !e.is_unselectable
            && !e.is_departed
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn build_battle_spec_from_request(
    body: &Value,
    plan: Option<&Value>,
    auto_ult: bool,
) -> Result<(BattleSetupSpec, Vec<String>, f64, usize, i64, String), (u16, String)> {
    let stage_id = body
        .get("stage_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| (400, "缺少 stage_id 参数。".to_string()))?;
    let team = parse_pre_battle_team_from_json(body, plan)
        .map_err(|e| (400, format!("仿真参数无效: {e}")))?;
    let team_names: Vec<String> = team.iter().map(|m| m.name.clone()).collect();
    let technique_users: Vec<String> = body
        .get("technique_users")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| team_names.clone());
    let extra_maze_buff_ids: Vec<i64> = body
        .get("extra_maze_buff_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let crit_str = body
        .get("crit_mode")
        .and_then(Value::as_str)
        .unwrap_or("expected")
        .to_ascii_lowercase();
    let crit_mode = match crit_str.as_str() {
        "always" => CritMode::Always,
        "never" => CritMode::Never,
        _ => CritMode::Expected,
    };
    let av_budget = body
        .get("av_budget")
        .and_then(Value::as_f64)
        .unwrap_or(450.0);
    let max_steps = body
        .get("max_steps")
        .and_then(Value::as_u64)
        .unwrap_or(220) as usize;
    let seed = body.get("seed").and_then(Value::as_i64).unwrap_or(42);

    let spec = BattleSetupSpec {
        stage_id,
        team,
        technique_users,
        extra_maze_buff_ids,
        initial_sp: 3,
        initial_energies: FxHashMap::default(),
        override_initial_hps: FxHashMap::default(),
        auto_ult,
        crit_mode: Some(crit_mode),
        team_leader: body
            .get("team_leader")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_element: body
            .get("entry_element")
            .and_then(Value::as_str)
            .map(str::to_string),
        entry_toughness: body.get("entry_toughness").and_then(Value::as_f64),
        defer_opening_drain: false,
    };
    Ok((spec, team_names, av_budget, max_steps, seed, crit_str))
}

#[derive(Clone)]
struct SensitivityHit {
    hit_index: usize,
    av: f64,
    cycle: i32,
    wave: i32,
    attacker_name: String,
    baseline_target: String,
    candidates: Vec<String>,
    probs: FxHashMap<String, f64>,
}

#[derive(Clone)]
struct SensitivityAltResult {
    item_idx: usize,
    cand_idx: usize,
    target_name: String,
    probability: f64,
    cleared: bool,
    team_wiped: bool,
    final_av: f64,
    final_cycle: i32,
    total_damage: f64,
    av_delta: f64,
    damage_delta: f64,
    status_changed: bool,
    timeline_diverged: bool,
}

fn handle_sensitivity(
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> Result<Value, (u16, String)> {
    let plan = body.get("plan");
    let (spec, _team_names, av_budget, max_steps, seed, crit_str) =
        build_battle_spec_from_request(body, plan, true)?;
    let stage_id = spec.stage_id;
    let max_hits = body
        .get("max_hits")
        .and_then(Value::as_u64)
        .unwrap_or(12) as usize;
    let mc_runs = body.get("mc_runs").and_then(Value::as_u64).unwrap_or(0) as usize;
    let av_threshold = body
        .get("av_threshold")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let dmg_pct_threshold = body
        .get("dmg_pct_threshold")
        .and_then(Value::as_f64)
        .unwrap_or(0.02);

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let base_sim = build_battle(&mut loader, &spec)
        .map_err(|e| (400, format!("构建战斗失败: {e}")))?;

    let mut base_run = base_sim.clone();
    let base_summary = base_run
        .run_until_av(av_budget, max_steps)
        .map_err(|e| (500, format!("基线仿真失败: {e}")))?;
    let base_total_dmg = sim_player_damage(&base_run);
    let base_dmg_ref = base_total_dmg.max(1.0);

    let mut enemy_names: FxHashSet<String> = FxHashSet::default();
    let mut ally_entities: Vec<(String, f64)> = Vec::new();
    for e in &base_sim.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.clone());
        } else if !e.is_countdown && !e.is_battle_event && !e.is_stage_controller {
            ally_entities.push((e.name.clone(), e.base_aggro.max(1.0)));
        }
    }
    for e in &base_run.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.clone());
        } else if !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && !ally_entities.iter().any(|(n, _)| n == &e.name)
        {
            ally_entities.push((e.name.clone(), e.base_aggro.max(1.0)));
        }
    }
    let ally_set: FxHashSet<String> = ally_entities.iter().map(|(n, _)| n.clone()).collect();
    let total_aggro: f64 = ally_entities.iter().map(|(_, w)| *w).sum::<f64>().max(1.0);

    let mut grouped_hits: Vec<(f64, String, String)> = Vec::new();
    let mut seen_hit_keys: FxHashSet<(i64, String)> = FxHashSet::default();
    for rec in &base_run.world.damage_log {
        if enemy_names.contains(&rec.attacker_id) && ally_set.contains(&rec.target_id) {
            let key = ((rec.av * 100.0).round() as i64, rec.attacker_id.clone());
            if seen_hit_keys.insert(key) {
                grouped_hits.push((rec.av, rec.attacker_id.clone(), rec.target_id.clone()));
            }
        }
    }
    let total_enemy_hits = grouped_hits.len();

    let mut selected_hits: Vec<SensitivityHit> = Vec::new();
    for (idx, (av, attacker, target)) in grouped_hits.into_iter().enumerate() {
        if selected_hits.len() >= max_hits {
            break;
        }
        if ally_entities.len() < 2 {
            continue;
        }
        let mut candidates = Vec::with_capacity(ally_entities.len());
        let mut probs = FxHashMap::default();
        for (cname, w) in &ally_entities {
            candidates.push(cname.clone());
            probs.insert(cname.clone(), *w / total_aggro);
        }
        selected_hits.push(SensitivityHit {
            hit_index: idx + 1,
            av,
            cycle: sim_cycle_from_av(av),
            wave: 1,
            attacker_name: attacker,
            baseline_target: target,
            candidates,
            probs,
        });
    }

    let mut tasks: Vec<(usize, usize, f64, String, String)> = Vec::new();
    for (item_idx, hit) in selected_hits.iter().enumerate() {
        for (cand_idx, cand_name) in hit.candidates.iter().enumerate() {
            if cand_name != &hit.baseline_target {
                tasks.push((
                    item_idx,
                    cand_idx,
                    hit.av,
                    hit.attacker_name.clone(),
                    cand_name.clone(),
                ));
            }
        }
    }

    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let n_jobs = (cpu_count / 2).clamp(1, 8).min(tasks.len().max(1)).max(1);
    let next_idx = Mutex::new(0usize);
    let alt_results: Mutex<Vec<SensitivityAltResult>> = Mutex::new(Vec::with_capacity(tasks.len()));
    let first_err: Mutex<Option<String>> = Mutex::new(None);

    if !tasks.is_empty() {
        std::thread::scope(|s| {
            for _ in 0..n_jobs {
                let next_idx = &next_idx;
                let alt_results = &alt_results;
                let first_err = &first_err;
                let tasks = &tasks;
                let selected_hits = &selected_hits;
                let worker_base = base_sim.clone();
                let base_turn_len = base_run.turn_log.len();
                std::thread::Builder::new()
                    .stack_size(16 * 1024 * 1024)
                    .spawn_scoped(s, move || loop {
                        if first_err.lock().unwrap().is_some() {
                            break;
                        }
                        let tidx = {
                            let mut g = next_idx.lock().unwrap();
                            if *g >= tasks.len() {
                                break;
                            }
                            let cur = *g;
                            *g += 1;
                            cur
                        };
                        let (item_idx, cand_idx, hit_av, ref atk, ref cand_name) = tasks[tidx];
                        let mut sim = worker_base.clone();
                        sim.world.oracle.enemy_retarget_oracle.borrow_mut().push((
                            hit_av,
                            atk.clone(),
                            cand_name.clone(),
                            false,
                            false,
                        ));
                        match sim.run_until_av(av_budget, max_steps) {
                            Ok(sum) => {
                                let alt_dmg = sim_player_damage(&sim);
                                let av_delta = sum.final_av - base_summary.final_av;
                                let dmg_delta = alt_dmg - base_total_dmg;
                                let status_changed = sum.victory != base_summary.victory
                                    || sum.defeat != base_summary.defeat
                                    || sum.final_cycle != base_summary.final_cycle;
                                let timeline_diverged = status_changed
                                    || av_delta.abs() > 1e-6
                                    || sim.turn_log.len() != base_turn_len;
                                let prob = selected_hits[item_idx]
                                    .probs
                                    .get(cand_name)
                                    .copied()
                                    .unwrap_or(0.0);
                                alt_results.lock().unwrap().push(SensitivityAltResult {
                                    item_idx,
                                    cand_idx,
                                    target_name: cand_name.clone(),
                                    probability: prob,
                                    cleared: sum.victory,
                                    team_wiped: sum.defeat,
                                    final_av: sum.final_av,
                                    final_cycle: sum.final_cycle,
                                    total_damage: alt_dmg,
                                    av_delta,
                                    damage_delta: dmg_delta,
                                    status_changed,
                                    timeline_diverged,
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
                    .expect("spawn sensitivity worker");
            }
        });
    }

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err((500, format!("敏感度重放失败: {e}")));
    }

    let mut grouped_alts: Vec<Vec<SensitivityAltResult>> = vec![Vec::new(); selected_hits.len()];
    for r in alt_results.into_inner().unwrap() {
        grouped_alts[r.item_idx].push(r);
    }

    let mut high_risk_count = 0usize;
    let mut items_json = Vec::with_capacity(selected_hits.len());
    for (idx, hit) in selected_hits.iter().enumerate() {
        let mut alts = std::mem::take(&mut grouped_alts[idx]);
        alts.sort_by_key(|a| a.cand_idx);
        let base_prob = hit.probs.get(&hit.baseline_target).copied().unwrap_or(0.0);
        let mut weighted_clear = base_prob * if base_summary.victory { 1.0 } else { 0.0 };
        let mut any_high = false;
        let mut any_medium = false;
        let mut av_deltas = vec![0.0_f64];
        let mut dmg_deltas = vec![0.0_f64];

        let mut alts_json = Vec::with_capacity(alts.len());
        for alt in &alts {
            weighted_clear += alt.probability * if alt.cleared { 1.0 } else { 0.0 };
            av_deltas.push(alt.av_delta);
            dmg_deltas.push(alt.damage_delta);
            if (base_summary.victory && !alt.cleared)
                || (!base_summary.defeat && alt.team_wiped)
                || (base_summary.victory && alt.cleared && alt.final_cycle > base_summary.final_cycle)
            {
                any_high = true;
            } else if alt.av_delta.abs() >= av_threshold
                || alt.damage_delta.abs() / base_dmg_ref >= dmg_pct_threshold
            {
                any_medium = true;
            }
            alts_json.push(json!({
                "target_name": alt.target_name,
                "probability": alt.probability,
                "cleared": alt.cleared,
                "team_wiped": alt.team_wiped,
                "final_av": round2(alt.final_av),
                "final_cycle": alt.final_cycle,
                "total_damage": round2(alt.total_damage),
                "av_delta": round2(alt.av_delta),
                "damage_delta": round2(alt.damage_delta),
                "status_changed": alt.status_changed,
                "timeline_diverged": alt.timeline_diverged,
            }));
        }

        let risk_level = if any_high {
            high_risk_count += 1;
            "high"
        } else if any_medium {
            "medium"
        } else {
            "low"
        };
        let max_av_delta = av_deltas.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min_av_delta = av_deltas.iter().copied().fold(f64::INFINITY, f64::min);
        let max_damage_delta = dmg_deltas
            .iter()
            .copied()
            .max_by(|a, b| a.abs().partial_cmp(&b.abs()).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or(0.0);

        items_json.push(json!({
            "hit_index": hit.hit_index,
            "av": round2(hit.av),
            "cycle": hit.cycle,
            "wave": hit.wave,
            "attacker_name": hit.attacker_name,
            "baseline_target": hit.baseline_target,
            "baseline_probability": base_prob,
            "candidates": hit.candidates,
            "risk_level": risk_level,
            "max_av_delta": round2(max_av_delta),
            "min_av_delta": round2(min_av_delta),
            "max_damage_delta": round2(max_damage_delta),
            "clear_rate_at_hit": weighted_clear.clamp(0.0, 1.0),
            "alternatives": alts_json,
        }));
    }

    let (mc_crit_mode, mc_clear_rate, mc_zero_cycle_rate) = if mc_runs > 0 {
        let clear_rate = if base_summary.victory { 1.0 } else { 0.0 };
        let zero_rate = if base_summary.victory && base_summary.final_cycle == 0 {
            1.0
        } else {
            0.0
        };
        (Some(crit_str), Some(clear_rate), Some(zero_rate))
    } else {
        (None, None, None)
    };

    Ok(json!({
        "stage_id": stage_id,
        "seed": seed,
        "total_enemy_hits": total_enemy_hits,
        "analyzed_hits": items_json.len(),
        "high_risk_count": high_risk_count,
        "mc_runs": mc_runs,
        "mc_crit_mode": mc_crit_mode,
        "mc_clear_rate": mc_clear_rate,
        "mc_zero_cycle_rate": mc_zero_cycle_rate,
        "items": items_json,
    }))
}

fn manual_candidate_pool(
    sim: &TurnSimulator,
    actor_name: &str,
    kind: ActionKind,
) -> (&'static str, Vec<String>) {
    let ctrl_key = match kind {
        ActionKind::Skill => "ControlSkill02",
        ActionKind::Ultimate => "ControlSkill03",
        _ => "ControlSkill01",
    };
    let default_sk = match kind {
        ActionKind::Skill => "Skill02",
        ActionKind::Ultimate => "Skill03",
        _ => "Skill01",
    };
    let sk_key = sim
        .world
        .control_skill_mapping
        .get(&(actor_name.to_string(), ctrl_key.to_string()))
        .map(String::as_str)
        .unwrap_or(default_sk);
    let target_type = sim
        .skill_sets
        .get(actor_name)
        .and_then(|ss| ss.skill_target_infos.get(sk_key))
        .and_then(|info| info.get("TargetType").and_then(Value::as_str))
        .unwrap_or("");
    if matches!(
        target_type,
        "Caster"
            | "Self"
            | "AllTeamMember"
            | "AllTeamMemberExceptSelf"
            | "AllEnemy"
            | "AllFriend"
            | "None"
    ) {
        return ("none", Vec::new());
    }
    if target_type == "FriendSelect" {
        let allies = sim.valid_friend_select_targets(actor_name, sk_key);
        ("ally", allies)
    } else {
        let mut enemy_rows: Vec<(bool, f64, String)> = sim
            .world
            .entities
            .iter()
            .filter(|e| {
                e.is_enemy
                    && !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_stage_controller
                    && !e.is_unselectable
                    && !e.is_departed
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
            })
            .map(|e| (e.is_boss, e.current_hp, e.name.clone()))
            .collect();
        enemy_rows.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.total_cmp(&a.1))
        });
        let enemies: Vec<String> = enemy_rows.into_iter().map(|(_, _, n)| n).collect();
        ("enemy", enemies)
    }
}

fn capture_manual_state(
    sim: &TurnSimulator,
    prompt: Option<Value>,
    cleared: bool,
    team_wiped: bool,
) -> Value {
    let mut enemy_names: FxHashSet<String> = FxHashSet::default();
    for e in &sim.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.clone());
        }
    }
    let active_name = sim
        .world
        .current_turn_entity
        .clone()
        .unwrap_or_default();

    let mut allies_out = Vec::new();
    let mut enemies_out = Vec::new();
    let mut action_bar: Vec<(i32, f64, Value)> = Vec::new();

    for e in &sim.world.entities {
        if e.is_stage_controller {
            continue;
        }
        let alive = e.current_hp > 0.0 || e.is_infinite_hp;
        let eff_spd = sim
            .world
            .calculate_entity_stat_ref(&e.name, StatType::Speed, false, None)
            .max(1e-6);
        let rem_av = e.remaining_av(eff_spd);
        if alive && e.have_action_delay && rem_av < 1e8 {
            let is_active = e.name == active_name;
            let ord_flag = if is_active { 0 } else { 1 };
            action_bar.push((
                ord_flag,
                rem_av,
                json!({
                    "name": e.name,
                    "is_enemy": e.is_enemy,
                    "is_countdown": e.is_countdown || e.is_battle_event,
                    "is_memosprite": e.is_memosprite,
                    "remaining_av": round2(rem_av),
                    "is_active": is_active,
                    "element": e.element,
                    "avatar_id": e.avatar_id,
                }),
            ));
        }
        if e.is_countdown || e.is_battle_event {
            continue;
        }

        let mut mods_out = Vec::new();
        for uid in sim.world.modifier_engine.get_owner_modifier_uids(&e.name, None) {
            if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                if !m.destroyed {
                    mods_out.push(json!({
                        "name": m.name,
                        "layer": m.layer,
                        "max_layer": m.max_layer,
                        "life_time": m.life_time.map(round1),
                        "caster": m.caster_id,
                    }));
                }
            }
        }
        let eff_max_hp = sim
            .world
            .calculate_entity_stat_ref(&e.name, StatType::MaxHpPercent, false, None)
            .max(e.base_max_hp)
            .max(1.0);

        if !e.is_enemy {
            let can_ult_now = alive && sim.can_cast_ultimate(&e.name);
            let (ult_side, ult_cands) = if can_ult_now {
                manual_candidate_pool(sim, &e.name, ActionKind::Ultimate)
            } else {
                ("none", Vec::new())
            };
            allies_out.push(json!({
                "name": e.name,
                "avatar_id": e.avatar_id,
                "element": if e.element.is_empty() { "Physical" } else { e.element.as_str() },
                "path": if e.path.is_empty() { "Warrior" } else { e.path.as_str() },
                "is_memosprite": e.is_memosprite,
                "master_name": e.master_name,
                "alive": alive,
                "current_hp": round1(e.current_hp),
                "max_hp": round1(eff_max_hp),
                "shield": round1(e.shield),
                "energy": round1(e.energy),
                "max_energy": round1(e.max_energy),
                "can_ult": can_ult_now,
                "ult_target_side": ult_side,
                "ult_candidates": ult_cands,
                "speed": round2(eff_spd),
                "remaining_av": if rem_av < 1e8 { Some(round2(rem_av)) } else { None },
                "modifiers": mods_out,
            }));
        } else if alive {
            enemies_out.push(json!({
                "name": e.name,
                "is_boss": e.is_boss,
                "alive": alive,
                "current_hp": round1(e.current_hp),
                "max_hp": round1(eff_max_hp),
                "shield": round1(e.shield),
                "current_toughness": round1(e.current_toughness),
                "max_toughness": round1(e.max_toughness),
                "is_broken": e.is_broken,
                "weaknesses": e.weaknesses,
                "speed": round2(eff_spd),
                "remaining_av": if rem_av < 1e8 { Some(round2(rem_av)) } else { None },
                "modifiers": mods_out,
            }));
        }
    }

    action_bar.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let action_bar_json: Vec<Value> = action_bar.into_iter().take(12).map(|(_, _, v)| v).collect();

    let timeline: Vec<Value> = sim
        .turn_log
        .iter()
        .enumerate()
        .map(|(idx, ev)| {
            let is_enemy = enemy_names.contains(&ev.actor_name);
            let is_system =
                ev.actor_name.starts_with("__") || ev.actor_name.starts_with("BattleEvent_");
            let side = if is_system {
                "system"
            } else if is_enemy {
                "enemy"
            } else {
                "ally"
            };
            json!({
                "seq": idx + 1,
                "av": round2(ev.av),
                "cycle": ev.cycle,
                "wave": ev.wave,
                "side": side,
                "actor": ev.actor_name,
                "is_enemy": is_enemy,
                "is_ult": ev.action_kind == "Ultimate",
                "action_type": ev.action_kind,
                "skill_id": 0,
                "skill_name": ev.ability_name,
                "damage": round2(ev.damage_dealt),
                "sp_after": ev.sp_after,
            })
        })
        .collect();

    json!({
        "av": round2(sim.world.current_av),
        "cycle": sim.current_cycle(),
        "wave": sim.world.current_wave,
        "sp": sim.world.sp.current_sp,
        "max_sp": sim.world.sp.max_sp,
        "elation_points": round1(sim.world.elation_points),
        "in_elation_time": sim.world.in_elation_time,
        "total_damage": round2(sim_player_damage(sim).max(0.0)),
        "cleared": cleared,
        "team_wiped": team_wiped,
        "active_actor": active_name,
        "allies": allies_out,
        "enemies": enemies_out,
        "action_bar": action_bar_json,
        "timeline": timeline,
        "prompt": prompt,
    })
}

fn synthesize_manual_plan(
    team_names: &[String],
    recorded_decisions: &[Value],
    base_plan: Option<&Value>,
) -> Value {
    let mut turn_actions: FxHashMap<String, BTreeMap<String, String>> = FxHashMap::default();
    let mut turn_targets: FxHashMap<String, BTreeMap<String, String>> = FxHashMap::default();
    let mut ult_targets: FxHashMap<String, BTreeMap<String, String>> = FxHashMap::default();
    let mut turn_counters: FxHashMap<String, usize> = FxHashMap::default();
    let mut ult_counters: FxHashMap<String, usize> = FxHashMap::default();

    for item in recorded_decisions {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "turn" {
            let actor = item.get("actor").and_then(Value::as_str).unwrap_or("");
            if actor.is_empty() {
                continue;
            }
            let idx = item
                .get("turn_index")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or_else(|| *turn_counters.get(actor).unwrap_or(&0) + 1);
            turn_counters.insert(actor.to_string(), idx);
            let act = item.get("action").and_then(Value::as_str).unwrap_or("basic");
            let act_label = if matches!(act, "skill" | "e" | "Skill") {
                "skill"
            } else {
                "basic"
            };
            turn_actions
                .entry(actor.to_string())
                .or_default()
                .insert(idx.to_string(), act_label.to_string());
            if let Some(t) = item.get("target").and_then(Value::as_str) {
                if !t.is_empty() {
                    turn_targets
                        .entry(actor.to_string())
                        .or_default()
                        .insert(idx.to_string(), t.to_string());
                }
            }
        } else if kind == "ult" {
            if let Some(casts) = item.get("casts").and_then(Value::as_array) {
                for c in casts {
                    let actor = c.get("actor").and_then(Value::as_str).unwrap_or("");
                    if actor.is_empty() {
                        continue;
                    }
                    let uidx = *ult_counters.get(actor).unwrap_or(&0) + 1;
                    ult_counters.insert(actor.to_string(), uidx);
                    if let Some(t) = c.get("target").and_then(Value::as_str) {
                        if !t.is_empty() {
                            ult_targets
                                .entry(actor.to_string())
                                .or_default()
                                .insert(uidx.to_string(), t.to_string());
                        }
                    }
                }
            }
        } else if kind == "ult_now" {
            let actor = item.get("actor").and_then(Value::as_str).unwrap_or("");
            if !actor.is_empty() {
                let uidx = *ult_counters.get(actor).unwrap_or(&0) + 1;
                ult_counters.insert(actor.to_string(), uidx);
                if let Some(t) = item.get("target").and_then(Value::as_str) {
                    if !t.is_empty() {
                        ult_targets
                            .entry(actor.to_string())
                            .or_default()
                            .insert(uidx.to_string(), t.to_string());
                    }
                }
            }
        }
    }

    let aim = base_plan
        .and_then(|p| p.get("aim"))
        .and_then(Value::as_str)
        .unwrap_or("boss");
    let members_json: Vec<Value> = team_names
        .iter()
        .map(|name| {
            let base_mp = base_plan
                .and_then(|p| p.get("members"))
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|m| m.get("member").and_then(Value::as_str) == Some(name.as_str()))
                });
            let rotation = base_mp
                .and_then(|m| m.get("rotation"))
                .and_then(Value::as_str)
                .unwrap_or("skill-every-3");
            let auto_ult = base_mp
                .and_then(|m| m.get("auto_ult"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            json!({
                "member": name,
                "rotation": rotation,
                "actions": turn_actions.get(name).cloned().unwrap_or_default(),
                "targets": turn_targets.get(name).cloned().unwrap_or_default(),
                "ult_targets": ult_targets.get(name).cloned().unwrap_or_default(),
                "auto_ult": auto_ult,
            })
        })
        .collect();

    json!({
        "aim": aim,
        "members": members_json,
    })
}

fn prefix_member_action(
    prefix_plan: Option<&Value>,
    actor_name: &str,
    turn_idx: usize,
    can_skill: bool,
) -> (ActionKind, Option<Vec<String>>) {
    let mp = prefix_plan
        .and_then(|p| p.get("members"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|m| m.get("member").and_then(Value::as_str) == Some(actor_name))
        });
    let explicit_act = mp
        .and_then(|m| m.get("actions"))
        .and_then(|a| a.get(&turn_idx.to_string()))
        .and_then(Value::as_str);
    let want_skill = match explicit_act {
        Some("skill") | Some("e") => true,
        Some("basic") | Some("a") => false,
        _ => {
            let rot = mp
                .and_then(|m| m.get("rotation"))
                .and_then(Value::as_str)
                .unwrap_or("skill")
                .to_ascii_lowercase();
            match rot.as_str() {
                "basic" | "a" => false,
                "skill-every-2" | "ea" => (turn_idx - 1) % 2 == 0,
                "skill-every-3" | "eaa" => (turn_idx - 1) % 3 == 0,
                "basic-every-2" | "ae" => (turn_idx - 1) % 2 == 1,
                _ => true,
            }
        }
    };
    let kind = if want_skill && can_skill {
        ActionKind::Skill
    } else {
        ActionKind::Basic
    };
    let target = mp
        .and_then(|m| m.get("targets"))
        .and_then(|t| t.get(&turn_idx.to_string()))
        .or_else(|| mp.and_then(|m| m.get("default_target")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_string()]);
    (kind, target)
}

fn handle_manual_step(
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    body: &Value,
) -> Result<Value, (u16, String)> {
    let prefix_plan = body.get("prefix_plan").filter(|v| v.is_object());
    let (spec, team_names, av_budget, max_steps, _seed, _crit_str) =
        build_battle_spec_from_request(body, prefix_plan, false)?;
    let prefix_until_seq = body
        .get("prefix_until_seq")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let auto_finish = body
        .get("auto_finish")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pause_ult_windows = body
        .get("pause_ult_windows")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let decisions: Vec<Value> = body
        .get("decisions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let mut loader = GameDataLoader::with_ability_index(&data_root, Arc::clone(ability_index));
    let mut sim = build_battle(&mut loader, &spec)
        .map_err(|e| (400, format!("构建战斗失败: {e}")))?;
    if !sim.battle_started {
        sim.start_battle(false)
            .map_err(|e| (500, format!("启动战斗失败: {e}")))?;
    }

    let mut cursor = 0usize;
    let mut recorded_decisions: Vec<Value> = Vec::new();
    let mut turn_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut declined_ult_fps: FxHashSet<String> = FxHashSet::default();
    let mut held_ult_actors: FxHashSet<String> = FxHashSet::default();

    macro_rules! process_ult_window {
        ($window_actor:expr) => {{
            loop {
                sim.check_and_transition_wave()
                    .map_err(|e| (500, format!("波次切换失败: {e}")))?;
                if !manual_has_living_side(&sim, true) || !manual_has_living_side(&sim, false) {
                    break;
                }
                let ready_allies: Vec<(String, f64, f64)> = sim
                    .world
                    .entities
                    .iter()
                    .filter(|e| {
                        !e.is_enemy
                            && !e.is_countdown
                            && !e.is_battle_event
                            && !e.is_stage_controller
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                            && sim.can_cast_ultimate(&e.name)
                    })
                    .map(|e| (e.name.clone(), e.energy, e.max_energy))
                    .collect();
                // Any actor no longer ready (just cast ult) leaves the held set so future refills pause cleanly.
                held_ult_actors.retain(|name| ready_allies.iter().any(|(n, _, _)| n == name));
                if ready_allies.is_empty() {
                    break;
                }
                // Let opening AV 0.00 be handled by the first turn/auto_turn prompt instead of double-pausing.
                if sim.turn_log.is_empty() && sim.world.current_av <= 1e-6 {
                    break;
                }
                let fp = format!(
                    "{}:{:.2}:{}",
                    sim.turn_log.len(),
                    sim.world.current_av,
                    ready_allies
                        .iter()
                        .map(|(n, en, _)| format!("{n}@{en:.1}"))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                if declined_ult_fps.contains(&fp) {
                    break;
                }
                let in_prefix = prefix_plan.is_some() && sim.turn_log.len() < prefix_until_seq;
                if in_prefix {
                    let mut casts_rec = Vec::new();
                    for (uname, _, _) in &ready_allies {
                        let _ = sim.cast_ultimate(uname, None);
                        casts_rec.push(json!({ "actor": uname, "target": null }));
                    }
                    if !casts_rec.is_empty() {
                        recorded_decisions.push(json!({
                            "kind": "ult",
                            "window": "after_action",
                            "casts": casts_rec,
                        }));
                        continue;
                    }
                    break;
                }
                if cursor < decisions.len() {
                    if decisions[cursor].get("kind").and_then(Value::as_str) == Some("ult") {
                        let dec = decisions[cursor].clone();
                        cursor += 1;
                        let raw_casts = dec
                            .get("casts")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if raw_casts.is_empty() {
                            declined_ult_fps.insert(fp);
                            for (uname, _, _) in &ready_allies {
                                held_ult_actors.insert(uname.clone());
                            }
                            break;
                        }
                        let mut casts_rec = Vec::new();
                        for c in raw_casts {
                            let cname = c.get("actor").and_then(Value::as_str).unwrap_or("");
                            if cname.is_empty() {
                                continue;
                            }
                            let tgt_opt = c
                                .get("target")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(|s| vec![s.to_string()]);
                            if sim
                                .cast_ultimate(cname, tgt_opt.clone())
                                .map_err(|e| (500, format!("释放终结技失败: {e}")))?
                            {
                                sim.check_and_transition_wave()
                                    .map_err(|e| (500, format!("波次切换失败: {e}")))?;
                                held_ult_actors.remove(cname);
                                casts_rec.push(json!({
                                    "actor": cname,
                                    "target": tgt_opt.and_then(|v| v.into_iter().next()),
                                }));
                            }
                        }
                        recorded_decisions.push(json!({
                            "kind": "ult",
                            "window": "after_action",
                            "casts": casts_rec,
                        }));
                        continue;
                    } else {
                        // Replay consistency: past decision at cursor was a turn/ult_now/proceed.
                        break;
                    }
                }
                if auto_finish {
                    let mut casts_rec = Vec::new();
                    for (uname, _, _) in &ready_allies {
                        if sim
                            .cast_ultimate(uname, None)
                            .map_err(|e| (500, format!("自动释放终结技失败: {e}")))?
                        {
                            sim.check_and_transition_wave()
                                .map_err(|e| (500, format!("波次切换失败: {e}")))?;
                            casts_rec.push(json!({ "actor": uname, "target": null }));
                        }
                    }
                    if !casts_rec.is_empty() {
                        recorded_decisions.push(json!({
                            "kind": "ult",
                            "window": "after_action",
                            "casts": casts_rec,
                        }));
                        continue;
                    }
                    break;
                }
                let has_newly_ready = ready_allies
                    .iter()
                    .any(|(n, _, _)| !held_ult_actors.contains(n));
                if !pause_ult_windows && !has_newly_ready {
                    break;
                }
                // If a controllable ally is ALREADY landing at this exact AV (0 remaining AV, e.g. pulled
                // up by Robin/Sunday Ult), land directly on their turn instead of showing a redundant
                // pre-turn ult window (they can still 1-click Ult or E first on their own turn!).
                let immediate_player_turn_at_same_av =
                    sim.peek_landing_av() <= sim.world.current_av + 1e-6
                        && sim.world.entities.iter().any(|e| {
                            !e.is_enemy
                                && !e.is_countdown
                                && !e.is_battle_event
                                && !e.is_stage_controller
                                && !e.is_memosprite
                                && (e.current_hp > 0.0 || e.is_infinite_hp)
                                && (sim.world.ready_queue.first().map(String::as_str)
                                    == Some(e.name.as_str())
                                    || (e.have_action_delay && e.remaining_av(100.0) <= 1e-6))
                        });
                if !pause_ult_windows && immediate_player_turn_at_same_av {
                    break;
                }
                let ready_opts: Vec<Value> = ready_allies
                    .iter()
                    .map(|(uname, en, max_en)| {
                        let (side, cands) = manual_candidate_pool(&sim, uname, ActionKind::Ultimate);
                        json!({
                            "actor": uname,
                            "energy": round1(*en),
                            "max_energy": round1(*max_en),
                            "target_side": side,
                            "candidates": cands,
                        })
                    })
                    .collect();
                let prompt = json!({
                    "kind": "ultimate_window",
                    "window": "after_action",
                    "window_label": "可插队终结技窗口",
                    "turn_actor": $window_actor,
                    "trigger_actor": $window_actor,
                    "ready_ults": ready_opts,
                });
                return Ok(json!({
                    "status": "awaiting_decision",
                    "state": capture_manual_state(&sim, Some(prompt), false, false),
                    "decisions_consumed": cursor,
                    "recorded_decisions": recorded_decisions,
                    "derived_plan": synthesize_manual_plan(&team_names, &recorded_decisions, prefix_plan),
                }));
            }
        }};
    }

    for _ in 0..max_steps {
        sim.check_and_transition_wave()
            .map_err(|e| (500, format!("波次切换失败: {e}")))?;
        if !manual_has_living_side(&sim, true) || !manual_has_living_side(&sim, false) {
            break;
        }
        let next_av = sim.peek_landing_av();
        if next_av > av_budget + 1e-6 {
            break;
        }

        process_ult_window!("");

        for _ in 0..16 {
            if sim.world.current_turn_entity.is_some() {
                break;
            }
            if !manual_has_living_side(&sim, true) || !manual_has_living_side(&sim, false) {
                break;
            }
            if sim
                .advance_to_next_turn()
                .map_err(|e| (500, format!("推进回合失败: {e}")))?
                .is_none()
            {
                break;
            }
        }
        let Some(actor_name) = sim.world.current_turn_entity.clone() else {
            break;
        };

        let (is_enemy, is_countdown, is_battle_event, is_dead, is_memosprite, is_player_controlled) =
            sim.world
                .get_entity(&actor_name)
                .map(|e| {
                    (
                        e.is_enemy,
                        e.is_countdown,
                        e.is_battle_event,
                        e.current_hp <= 0.0 && !e.is_infinite_hp,
                        e.is_memosprite,
                        e.is_player_controlled,
                    )
                })
                .unwrap_or((true, false, false, true, false, false));

        let is_auto_memosprite = is_memosprite && !is_player_controlled;
        let is_auto_turn =
            is_enemy || is_countdown || is_battle_event || is_dead || is_auto_memosprite;

        if is_auto_turn {
            while cursor < decisions.len()
                && decisions[cursor].get("kind").and_then(Value::as_str) == Some("ult_now")
            {
                let before_actor = decisions[cursor]
                    .get("before_actor")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let matches_auto_turn = if !before_actor.is_empty() {
                    before_actor == actor_name
                } else {
                    sim.turn_log.is_empty()
                };
                if !matches_auto_turn {
                    break;
                }
                let dec = decisions[cursor].clone();
                cursor += 1;
                let u_actor = dec.get("actor").and_then(Value::as_str).unwrap_or("");
                let u_tgt = dec
                    .get("target")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| vec![s.to_string()]);
                if !u_actor.is_empty() && sim.can_cast_ultimate(u_actor) {
                    if sim
                        .cast_ultimate(u_actor, u_tgt.clone())
                        .map_err(|e| (500, format!("释放终结技失败: {e}")))?
                    {
                        sim.check_and_transition_wave()
                            .map_err(|e| (500, format!("波次切换失败: {e}")))?;
                        recorded_decisions.push(json!({
                            "kind": "ult_now",
                            "actor": u_actor,
                            "before_actor": actor_name,
                            "target": u_tgt.and_then(|v| v.into_iter().next()),
                        }));
                    }
                }
            }
            if !manual_has_living_side(&sim, true) || !manual_has_living_side(&sim, false) {
                break;
            }
            if sim.world.current_turn_entity.is_none() {
                continue;
            }

            let in_prefix_auto = prefix_plan.is_some() && sim.turn_log.len() < prefix_until_seq;
            if cursor < decisions.len()
                && decisions[cursor].get("kind").and_then(Value::as_str) == Some("proceed")
            {
                cursor += 1;
            } else if !auto_finish
                && !in_prefix_auto
                && !is_dead
                && !is_countdown
                && !is_battle_event
                && sim.turn_log.is_empty()
                && sim.world.current_av <= 1e-6
            {
                let any_ready_ult = sim.world.entities.iter().any(|e| {
                    !e.is_enemy
                        && !e.is_countdown
                        && !e.is_battle_event
                        && !e.is_stage_controller
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                        && sim.can_cast_ultimate(&e.name)
                });
                if any_ready_ult {
                    let prompt = json!({
                        "kind": "auto_turn",
                        "actor": actor_name,
                        "is_memosprite": is_auto_memosprite,
                        "is_enemy": is_enemy,
                    });
                    return Ok(json!({
                        "status": "awaiting_decision",
                        "state": capture_manual_state(&sim, Some(prompt), false, false),
                        "decisions_consumed": cursor,
                        "recorded_decisions": recorded_decisions,
                        "derived_plan": synthesize_manual_plan(&team_names, &recorded_decisions, prefix_plan),
                    }));
                }
            }

            sim.execute_current_turn(None, None)
                .map_err(|e| (500, format!("执行自动回合失败: {e}")))?;
            process_ult_window!(actor_name.as_str());
            continue;
        }

        let t_idx = *turn_counts.get(&actor_name).unwrap_or(&0) + 1;
        let can_skill = sim.world.can_consume_sp_with_boost(&actor_name, 1);
        let in_prefix = prefix_plan.is_some() && sim.turn_log.len() < prefix_until_seq;

        if in_prefix {
            let (kind, tgt) = prefix_member_action(prefix_plan, &actor_name, t_idx, can_skill);
            turn_counts.insert(actor_name.clone(), t_idx);
            sim.execute_current_turn(Some(kind), tgt.clone())
                .map_err(|e| (500, format!("执行前缀回合失败: {e}")))?;
            recorded_decisions.push(json!({
                "kind": "turn",
                "actor": actor_name,
                "action": if kind == ActionKind::Skill { "skill" } else { "basic" },
                "target": tgt.and_then(|v| v.into_iter().next()),
                "turn_index": t_idx,
            }));
            process_ult_window!(actor_name.as_str());
            continue;
        }

        while cursor < decisions.len()
            && decisions[cursor].get("kind").and_then(Value::as_str) == Some("ult_now")
        {
            let dec = decisions[cursor].clone();
            cursor += 1;
            let u_actor = dec.get("actor").and_then(Value::as_str).unwrap_or("");
            let u_tgt = dec
                .get("target")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_string()]);
            if !u_actor.is_empty() && sim.can_cast_ultimate(u_actor) {
                if sim
                    .cast_ultimate(u_actor, u_tgt.clone())
                    .map_err(|e| (500, format!("释放终结技失败: {e}")))?
                {
                    sim.check_and_transition_wave()
                        .map_err(|e| (500, format!("波次切换失败: {e}")))?;
                    recorded_decisions.push(json!({
                        "kind": "ult_now",
                        "actor": u_actor,
                        "target": u_tgt.and_then(|v| v.into_iter().next()),
                    }));
                }
            }
        }
        if !manual_has_living_side(&sim, true) || !manual_has_living_side(&sim, false) {
            break;
        }
        if sim.world.current_turn_entity.is_none() {
            continue;
        }
        let can_skill = sim.world.can_consume_sp_with_boost(&actor_name, 1);

        if cursor < decisions.len() {
            if decisions[cursor].get("kind").and_then(Value::as_str) == Some("turn") {
                let dec = decisions[cursor].clone();
                cursor += 1;
                let raw_act = dec
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("basic")
                    .to_ascii_lowercase();
                let kind = if matches!(raw_act.as_str(), "skill" | "e") && can_skill {
                    ActionKind::Skill
                } else {
                    ActionKind::Basic
                };
                let tgt = dec
                    .get("target")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| vec![s.to_string()]);
                turn_counts.insert(actor_name.clone(), t_idx);
                sim.execute_current_turn(Some(kind), tgt.clone())
                    .map_err(|e| (500, format!("执行手动回合失败: {e}")))?;
                recorded_decisions.push(json!({
                    "kind": "turn",
                    "actor": actor_name,
                    "action": if kind == ActionKind::Skill { "skill" } else { "basic" },
                    "target": tgt.and_then(|v| v.into_iter().next()),
                    "turn_index": t_idx,
                }));
                process_ult_window!(actor_name.as_str());
                continue;
            }
        }

        if auto_finish {
            let (kind, tgt) = prefix_member_action(prefix_plan, &actor_name, t_idx, can_skill);
            turn_counts.insert(actor_name.clone(), t_idx);
            sim.execute_current_turn(Some(kind), tgt.clone())
                .map_err(|e| (500, format!("自动完成回合失败: {e}")))?;
            recorded_decisions.push(json!({
                "kind": "turn",
                "actor": actor_name,
                "action": if kind == ActionKind::Skill { "skill" } else { "basic" },
                "target": tgt.and_then(|v| v.into_iter().next()),
                "turn_index": t_idx,
            }));
            process_ult_window!(actor_name.as_str());
            continue;
        }

        let (skill_side, skill_cands) = manual_candidate_pool(&sim, &actor_name, ActionKind::Skill);
        let (basic_side, basic_cands) = manual_candidate_pool(&sim, &actor_name, ActionKind::Basic);
        let sp_cost = sim
            .skill_sets
            .get(&actor_name)
            .map(|s| (-s.skill_sp_delta).max(0))
            .unwrap_or(1);
        let can_skill = sp_cost == 0 || sim.world.can_consume_sp_with_boost(&actor_name, sp_cost);
        let prompt = json!({
            "kind": "turn_action",
            "actor": actor_name,
            "is_natural_turn": true,
            "sp_cost": sp_cost,
            "can_skill": can_skill,
            "skill_target_side": skill_side,
            "skill_targets": skill_cands,
            "basic_target_side": basic_side,
            "basic_targets": basic_cands,
            "turn_index": t_idx,
        });
        return Ok(json!({
            "status": "awaiting_decision",
            "state": capture_manual_state(&sim, Some(prompt), false, false),
            "decisions_consumed": cursor,
            "recorded_decisions": recorded_decisions,
            "derived_plan": synthesize_manual_plan(&team_names, &recorded_decisions, prefix_plan),
        }));
    }

    let cleared = !manual_has_living_side(&sim, true);
    let team_wiped = !manual_has_living_side(&sim, false);
    Ok(json!({
        "status": "finished",
        "state": capture_manual_state(&sim, None, cleared, team_wiped),
        "decisions_consumed": cursor,
        "recorded_decisions": recorded_decisions,
        "derived_plan": synthesize_manual_plan(&team_names, &recorded_decisions, prefix_plan),
    }))
}

fn dispatch_request(
    stream: &mut TcpStream,
    repo_root: &Path,
    ability_index: &Arc<AbilityIndex>,
    req: &HttpRequest,
) -> std::io::Result<()> {
    if req.method == "OPTIONS" {
        return write_http_response(stream, 204, "text/plain; charset=utf-8", b"");
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/health") => send_json(stream, 200, &handle_health(ability_index)),
        ("GET", "/api/samples") => send_json(stream, 200, &handle_samples(repo_root)),
        ("GET", "/api/catalog") => send_json(stream, 200, &handle_catalog(repo_root, ability_index)),
        ("POST", "/api/sandbox/simulate") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            match handle_sandbox_simulate(repo_root, ability_index, &body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("POST", "/api/logs/reconcile") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            match handle_reconcile(repo_root, ability_index, &body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("POST", "/api/simulate") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            match handle_simulate(repo_root, ability_index, &body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("POST", "/api/export") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("导出请求格式无效: {e}")),
            };
            match handle_export(&body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("POST", "/api/logs/analyze") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            match handle_logs_analyze(repo_root, ability_index, &body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("POST", "/api/optimize") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            handle_optimize_sse(stream, repo_root, ability_index, &body)
        }
        ("POST", "/api/ai/parse-rotation") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            let text = body.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if text.is_empty() {
                return send_error(stream, 400, "缺少 text 字段");
            }
            let members: Vec<crate::llm::TeamMemberBrief> = body
                .get("members")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| {
                            let name = m.get("name").and_then(Value::as_str)?.to_string();
                            let valid_ally_targets = m
                                .get("valid_ally_targets")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(Value::as_str)
                                        .map(ToString::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            Some(crate::llm::TeamMemberBrief {
                                name,
                                current_policy: "E".to_string(),
                                actual_actions: String::new(),
                                skill_locked_after_ult: false,
                                valid_ally_targets,
                                current_ally_target: None,
                                damage_pct: 0.0,
                                ult_casts: 0,
                                ended_hp: 1.0,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let cfg = match crate::llm::LlmConfig::load() {
                Ok(c) => c,
                Err(e) => return send_error(stream, 503, &e),
            };
            match crate::llm::parse_text_rotation(&cfg, text, &members) {
                Ok(parsed) => send_json(
                    stream,
                    200,
                    &json!({
                        "summary": parsed.summary,
                        "policies": parsed.policies,
                        "ally_targets": parsed.ally_targets,
                        "enemy_target_policy": parsed.enemy_target_policy,
                    }),
                ),
                Err(e) => send_error(stream, 502, &e),
            }
        }
        ("POST", "/api/ai/guide") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            let cfg = match crate::llm::LlmConfig::load() {
                Ok(c) => c,
                Err(e) => return send_error(stream, 503, &e),
            };
            let sys = "你是《崩坏：星穹铁道》实战攻略作者。请把排轴模拟器验证通过的时间线总结成 3~5 条简明、可直接实机照抄的操作要点（控制在 250 字以内，不要堆砌底层代码名词）。";
            let user = format!(
                "以下是排轴结果 JSON，请输出 3~5 条「实机抄作业要点」：\n{}",
                serde_json::to_string(&body).unwrap_or_default()
            );
            match cfg.chat(sys, &user, 2048, 0.3) {
                Ok(guide) => send_json(stream, 200, &json!({ "guide": guide })),
                Err(e) => send_error(stream, 502, &e),
            }
        }
        ("POST", "/api/sensitivity") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            match handle_sensitivity(repo_root, ability_index, &body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("POST", "/api/manual/step") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => return send_error(stream, 400, &format!("请求体必须为合法 JSON: {e}")),
            };
            match handle_manual_step(repo_root, ability_index, &body) {
                Ok(v) => send_json(stream, 200, &v),
                Err((code, msg)) => send_error(stream, code, &msg),
            }
        }
        ("GET", _) => serve_static(stream, repo_root, &req.path),
        _ => send_error(stream, 405, "Method Not Allowed"),
    }
}

pub fn run_serve(repo_root: &Path, args: &ServeArgs) -> i32 {
    let data_root = repo_root.join("data").join("TurnBasedGameData");
    let ability_index = match AbilityIndex::load_from_root(&data_root) {
        Ok(idx) => Arc::new(idx),
        Err(e) => {
            eprintln!("Failed to load AbilityIndex: {e}");
            return 2;
        }
    };

    let addr = format!("{}:{}", args.host, args.port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to bind {addr}: {e}");
            return 1;
        }
    };

    println!(
        "Astral Axis pure-Rust HTTP server listening on http://{addr} (abilities={})",
        ability_index.abilities.len()
    );

    for conn in listener.incoming() {
        let Ok(mut stream) = conn else {
            continue;
        };
        let repo_root = repo_root.to_path_buf();
        let ability_index = Arc::clone(&ability_index);
        let _ = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                match read_http_request(&mut stream) {
                    Ok(Some(req)) => {
                        let _ = dispatch_request(&mut stream, &repo_root, &ability_index, &req);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let _ = send_error(&mut stream, 400, &e);
                    }
                }
            });
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_serve_args_defaults_and_overrides() {
        let def = parse_serve_args(&[]).unwrap();
        assert_eq!(def.host, "127.0.0.1");
        assert_eq!(def.port, 8765);

        let custom = parse_serve_args(&[
            "--host".to_string(),
            "0.0.0.0".to_string(),
            "--port".to_string(),
            "9000".to_string(),
        ])
        .unwrap();
        assert_eq!(custom.host, "0.0.0.0");
        assert_eq!(custom.port, 9000);
    }

    #[test]
    fn test_handle_export_json_csv_md() {
        let payload = json!({
            "meta": { "stage_id": 30511012 },
            "timeline": [{
                "seq": 1,
                "av": 10.5,
                "cycle": 0,
                "wave": 1,
                "side": "ally",
                "actor": "Kafka",
                "action_type": "Skill",
                "skill_name": "Caressing Moonlight",
                "sp_after": 2,
                "damage": 12345.0
            }]
        });

        let csv = handle_export(&json!({"format": "csv", "payload": payload})).unwrap();
        assert_eq!(csv["filename"], "astral_axis_30511012.csv");
        assert!(csv["content"].as_str().unwrap().contains("Kafka,Skill"));

        let md = handle_export(&json!({"format": "md", "payload": payload})).unwrap();
        assert_eq!(md["filename"], "astral_axis_30511012.md");
        assert!(md["content"].as_str().unwrap().contains("| 1 | 10.50 |"));
    }

    #[test]
    fn test_handle_health_shape() {
        let idx = AbilityIndex::default();
        let h = handle_health(&idx);
        assert_eq!(h["status"], "ok");
        assert_eq!(h["service"], "astral-axis-rust");
        assert_eq!(h["abilities_indexed"], 0);
    }

    #[test]
    fn test_synthesize_manual_plan_records_turns_and_ults() {
        let team = vec!["Kafka".to_string(), "Ruan Mei".to_string()];
        let decisions = vec![
            json!({"kind": "turn", "actor": "Kafka", "action": "skill", "target": "Boss", "turn_index": 1}),
            json!({"kind": "ult", "casts": [{"actor": "Ruan Mei", "target": null}]}),
            json!({"kind": "turn", "actor": "Ruan Mei", "action": "basic", "target": "Boss", "turn_index": 1}),
        ];
        let plan = synthesize_manual_plan(&team, &decisions, None);
        assert_eq!(plan["aim"], "boss");
        let members = plan["members"].as_array().unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["actions"]["1"], "skill");
        assert_eq!(members[0]["targets"]["1"], "Boss");
        assert_eq!(members[1]["actions"]["1"], "basic");
    }

    #[test]
    fn test_round2_and_cycle_helpers() {
        assert_eq!(round2(12.3456), 12.35);
        assert_eq!(sim_cycle_from_av(150.0), 0);
        assert_eq!(sim_cycle_from_av(150.1), 1);
        assert_eq!(sim_cycle_from_av(250.0), 1);
        assert_eq!(sim_cycle_from_av(250.1), 2);
    }
}
