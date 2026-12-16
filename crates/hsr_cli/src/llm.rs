//! OpenAI-compatible LLM integration for AI Rotation Coach, Natural-Language Rotation Import,
//! and Human-Readable Execution Guides (`hsr_cli::llm`).
//!
//! Architecture principle:
//! - LLM proposes high-level hypotheses (custom E/A sequences, ally targets, enemy aim),
//!   translates natural-language guides, and summarizes verified timelines.
//! - The pure-Rust `TurnSimulator` + `Legality Audit` remains the sole source of truth and
//!   strictly rejects any candidate that is illegal or worse than the current best.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustc_hash::FxHashMap;
use serde_json::{json, Value};

use hsr_kernel::audit::AuditReport;
use hsr_kernel::simulator::TurnSimulator;

use crate::freerun::RolloutMetrics;

#[derive(Debug, Clone)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl LlmConfig {
    /// Load LLM config from environment variables (`HSR_LLM_BASE_URL`, `HSR_LLM_API_KEY`,
    /// `HSR_LLM_MODEL`), falling back to `.env` in cwd or ancestor directories.
    pub fn load() -> Result<Self, String> {
        let mut file_vars = FxHashMap::default();
        if let Some(env_path) = find_dotenv() {
            if let Ok(raw) = std::fs::read_to_string(&env_path) {
                parse_dotenv(&raw, &mut file_vars);
            }
        }
        let get = |k: &str| -> Option<String> {
            std::env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| file_vars.get(k).cloned().filter(|v| !v.trim().is_empty()))
        };
        let base_url = get("HSR_LLM_BASE_URL")
            .ok_or_else(|| "未配置 HSR_LLM_BASE_URL（请在 .env 或环境变量中设置）".to_string())?;
        let api_key = get("HSR_LLM_API_KEY")
            .ok_or_else(|| "未配置 HSR_LLM_API_KEY（请在 .env 或环境变量中设置）".to_string())?;
        let model = get("HSR_LLM_MODEL").unwrap_or_else(|| "deepseek-v4.1-flash-1214".to_string());
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            model,
        })
    }

    pub fn chat(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: u32,
        temperature: f64,
    ) -> Result<String, String> {
        let endpoint = if self.base_url.ends_with("/v1") {
            format!("{}/chat/completions", self.base_url)
        } else {
            format!("{}/v1/chat/completions", self.base_url)
        };
        let body = json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": user_prompt}
            ],
            "max_tokens": max_tokens,
            "temperature": temperature
        });
        let payload = serde_json::to_vec(&body).map_err(|e| format!("serialize LLM body: {e}"))?;

        let mut last_err = String::new();
        for attempt in 0..2 {
            let mut child = Command::new("curl")
                .arg("-sS")
                .arg("--max-time")
                .arg("90")
                .arg("-X")
                .arg("POST")
                .arg(&endpoint)
                .arg("-H")
                .arg("Content-Type: application/json")
                .arg("-H")
                .arg(format!("Authorization: Bearer {}", self.api_key))
                .arg("--data-binary")
                .arg("@-")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("启动 curl 失败: {e}"))?;

            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(&payload)
                    .map_err(|e| format!("写入 curl stdin 失败: {e}"))?;
            }
            let output = child
                .wait_with_output()
                .map_err(|e| format!("等待 curl 失败: {e}"))?;
            if !output.status.success() {
                let err_s = String::from_utf8_lossy(&output.stderr);
                last_err = format!("LLM 请求失败 (exit={}): {}", output.status, err_s.trim());
                if attempt == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(800));
                    continue;
                }
                return Err(last_err);
            }
            let raw = String::from_utf8_lossy(&output.stdout);
            let v: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(e) => {
                    let preview: String = raw.chars().take(240).collect();
                    last_err = format!("解析 LLM 响应 JSON 失败 ({e}): {preview}");
                    if attempt == 0 && (preview.contains("502") || preview.contains("503") || preview.contains("504")) {
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        continue;
                    }
                    return Err(last_err);
                }
            };
            if let Some(err_obj) = v.get("error") {
                return Err(format!("LLM API 返回错误: {err_obj}"));
            }
            let content = v
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .ok_or_else(|| format!("LLM 响应缺少 choices[0].message.content: {raw}"))?;
            return Ok(content.trim().to_string());
        }
        Err(last_err)
    }
}

fn find_dotenv() -> Option<PathBuf> {
    let mut cur = std::env::current_dir().ok()?;
    for _ in 0..5 {
        let candidate = cur.join(".env");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

pub fn parse_dotenv(raw: &str, out: &mut FxHashMap<String, String>) {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim().to_string();
        let mut val = v.trim().to_string();
        if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            val = val[1..val.len() - 1].to_string();
        }
        if !key.is_empty() {
            out.insert(key, val);
        }
    }
}

/// Extract the first JSON object `{...}` from an LLM response (handles ```json fences).
pub fn extract_json_block(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            if end > start {
                let slice = &trimmed[start..=end];
                if let Ok(v) = serde_json::from_str::<Value>(slice) {
                    return Ok(v);
                }
            }
        }
    }
    Err(format!(
        "无法从 LLM 输出提取合法 JSON: {}",
        trimmed.chars().take(240).collect::<String>()
    ))
}

#[derive(Debug, Clone)]
pub struct TeamMemberBrief {
    pub name: String,
    pub current_policy: String,
    pub actual_actions: String,
    pub skill_locked_after_ult: bool,
    pub valid_ally_targets: Vec<String>,
    pub current_ally_target: Option<String>,
    pub damage_pct: f64,
    pub ult_casts: usize,
    pub ended_hp: f64,
}

#[derive(Debug, Clone)]
pub struct CoachBattleReport {
    pub stage_id: i64,
    pub max_av: f64,
    pub victory: bool,
    pub final_av: f64,
    pub final_wave: i32,
    pub player_damage: f64,
    pub ult_count: usize,
    pub enemy_target_policy: String,
    pub members: Vec<TeamMemberBrief>,
    pub wave_end_avs: Vec<(i32, f64)>,
    pub audit_notices: Vec<String>,
    pub history: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CoachHypothesis {
    pub reason: String,
    pub policies: FxHashMap<String, String>,
    pub ally_targets: FxHashMap<String, String>,
    pub ally_target_sequences: FxHashMap<String, Vec<String>>,
    pub enemy_target_policy: Option<String>,
    pub wave_enemy_target_policies: FxHashMap<i32, String>,
}

#[derive(Debug, Clone)]
pub struct CoachProposal {
    pub analysis: String,
    pub candidates: Vec<CoachHypothesis>,
}

/// Capability 1: Outer-loop AI Coach — reads a compact battle report from the Rust engine
/// and proposes 2~4 structured alternative strategy hypotheses (custom E/A cycles, ally targets,
/// enemy target policy) to escape local optima.
pub fn coach_propose_candidates(
    cfg: &LlmConfig,
    report: &CoachBattleReport,
) -> Result<CoachProposal, String> {
    let system = "你是《崩坏：星穹铁道》顶级排轴教练。你只负责根据战斗战报提出更优的高层策略假设，精确战斗计算和合法性检验由 Rust 内核完成。\
必须严格输出合法 JSON，不要输出多余说明。";

    let members_json: Vec<Value> = report
        .members
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "policy": m.current_policy,
                "actual_actions": m.actual_actions,
                "skill_locked_after_ult": m.skill_locked_after_ult,
                "valid_ally_targets": m.valid_ally_targets,
                "current_ally_target": m.current_ally_target,
                "damage_pct": (m.damage_pct * 10.0).round() / 10.0,
                "ult_casts": m.ult_casts,
                "alive_at_end": m.ended_hp > 0.0,
            })
        })
        .collect();

    let report_json = json!({
        "stage_id": report.stage_id,
        "max_av": report.max_av,
        "victory": report.victory,
        "final_av": (report.final_av * 100.0).round() / 100.0,
        "final_wave": report.final_wave,
        "player_damage": report.player_damage.round(),
        "ult_count": report.ult_count,
        "enemy_target_policy": report.enemy_target_policy,
        "wave_end_avs": report.wave_end_avs,
        "members": members_json,
        "audit_notices": report.audit_notices,
        "already_tried": report.history,
    });

    let user = format!(
        "当前 Rust 搜轴结果战报如下：\n{}\n\n\
请分析当前轴的瓶颈（如战技点分配、辅C/主C循环节奏、单拐目标、集火目标、生存压力），提出 3 个**彼此不同且未尝试过**的新策略候选，目标是在保证通关前提下进一步压低 final_av（未通关则优先打通）。\n\
约束：\n\
1. `policies` 的值只能由大写字母 `E` 和 `A` 组成的循环序列（长度 1~6，如 `E`, `A`, `EA`, `EAA`, `EEA`, `EEAA`, `EAE`, `EAAA`），支持非基础模板的自定义分段循环；若某角色 `skill_locked_after_ult=true`（开大后战技按钮隐藏、只能普攻），请不要浪费名额去改她开大后的 `EA/EAA` 模板（仅开大前选 `E` 或 `A` 有意义）；\n\
2. `ally_targets` 为固定单拐目标，`ally_target_sequences` 为**按释放次序轮换的单拐序列**（纯 Rust 搜索做不到的高阶策略！例如 `{{\"昔涟\": [\"长夜月\", \"风堇\", \"长夜月\"]}}` 表示第1次给长夜月、第2次给风堇、第3次及以后给长夜月，极适合轮流给不同队友挂专属增益的忆灵/辅助），目标名必须严格来自该角色的 `valid_ally_targets`；\n\
3. `enemy_target_policy` 为全局集火，`wave_enemy_target_policies` 为**分波次集火策略**（例如 `{{\"1\": \"lowest_hp\", \"2\": \"lowest_hp\", \"3\": \"boss\"}}`），值只能是 `boss` / `unbroken` / `broken` / `lowest_hp` / `center` 之一。\n\
严格输出以下 JSON 格式：\n\
{{\n\
  \"analysis\": \"一句话指出核心瓶颈\",\n\
  \"candidates\": [\n\
    {{\n\
      \"reason\": \"简短改动理由\",\n\
      \"policies\": {{\"角色名\": \"EEA\"}},\n\
      \"ally_targets\": {{\"角色名\": \"队友名\"}},\n\
      \"ally_target_sequences\": {{\"角色名\": [\"队友1\", \"队友2\", \"队友1\"]}},\n\
      \"enemy_target_policy\": \"boss\",\n\
      \"wave_enemy_target_policies\": {{\"1\": \"lowest_hp\", \"3\": \"boss\"}}\n\
    }}\n\
  ]\n\
}}",
        serde_json::to_string_pretty(&report_json).unwrap_or_default()
    );

    let raw = cfg.chat(system, &user, 4096, 0.4)?;
    let parsed = extract_json_block(&raw)?;
    let analysis = parsed
        .get("analysis")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let valid_members: FxHashMap<&str, &[String]> = report
        .members
        .iter()
        .map(|m| (m.name.as_str(), m.valid_ally_targets.as_slice()))
        .collect();

    let mut candidates = Vec::new();
    if let Some(arr) = parsed.get("candidates").and_then(Value::as_array) {
        for item in arr.iter().take(4) {
            let reason = item
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("AI 策略建议")
                .to_string();
            let mut policies = FxHashMap::default();
            if let Some(pm) = item.get("policies").and_then(Value::as_object) {
                for (k, v) in pm {
                    if valid_members.contains_key(k.as_str()) {
                        if let Some(s) = v.as_str() {
                            if let Some(clean) = sanitize_ea_sequence(s) {
                                policies.insert(k.clone(), clean);
                            }
                        }
                    }
                }
            }
            let mut ally_targets = FxHashMap::default();
            if let Some(am) = item.get("ally_targets").and_then(Value::as_object) {
                for (k, v) in am {
                    if let Some(allowed) = valid_members.get(k.as_str()) {
                        if let Some(tgt) = v.as_str() {
                            if allowed.iter().any(|a| a == tgt) {
                                ally_targets.insert(k.clone(), tgt.to_string());
                            }
                        }
                    }
                }
            }
            let mut ally_target_sequences = FxHashMap::default();
            if let Some(sm) = item.get("ally_target_sequences").and_then(Value::as_object) {
                for (k, v) in sm {
                    if let Some(allowed) = valid_members.get(k.as_str()) {
                        if let Some(seq_arr) = v.as_array() {
                            let clean_seq: Vec<String> = seq_arr
                                .iter()
                                .filter_map(Value::as_str)
                                .filter(|tgt| allowed.iter().any(|a| a == tgt))
                                .take(6)
                                .map(ToString::to_string)
                                .collect();
                            if !clean_seq.is_empty() {
                                ally_target_sequences.insert(k.clone(), clean_seq);
                            }
                        }
                    }
                }
            }
            let enemy_target_policy = item
                .get("enemy_target_policy")
                .and_then(Value::as_str)
                .filter(|m| matches!(*m, "boss" | "unbroken" | "broken" | "lowest_hp" | "center"))
                .map(ToString::to_string);
            let mut wave_enemy_target_policies = FxHashMap::default();
            if let Some(wm) = item
                .get("wave_enemy_target_policies")
                .and_then(Value::as_object)
            {
                for (wk, wv) in wm {
                    if let Ok(w_num) = wk.trim().parse::<i32>() {
                        if let Some(mode) = wv.as_str().filter(|m| {
                            matches!(*m, "boss" | "unbroken" | "broken" | "lowest_hp" | "center")
                        }) {
                            wave_enemy_target_policies.insert(w_num, mode.to_string());
                        }
                    }
                }
            }
            if !policies.is_empty()
                || !ally_targets.is_empty()
                || !ally_target_sequences.is_empty()
                || enemy_target_policy.is_some()
                || !wave_enemy_target_policies.is_empty()
            {
                candidates.push(CoachHypothesis {
                    reason,
                    policies,
                    ally_targets,
                    ally_target_sequences,
                    enemy_target_policy,
                    wave_enemy_target_policies,
                });
            }
        }
    }
    Ok(CoachProposal {
        analysis,
        candidates,
    })
}

#[derive(Debug, Clone)]
pub struct ParsedTextRotation {
    pub summary: String,
    pub policies: FxHashMap<String, String>,
    pub ally_targets: FxHashMap<String, String>,
    pub enemy_target_policy: Option<String>,
}

/// Capability 2: Natural-Language / Bilibili Rotation Text Importer — translates free-form
/// Chinese rotation descriptions into structured initial policies, ally targets, and enemy aim.
pub fn parse_text_rotation(
    cfg: &LlmConfig,
    user_text: &str,
    members: &[TeamMemberBrief],
) -> Result<ParsedTextRotation, String> {
    let system = "你是《崩坏：星穹铁道》排轴解析器。请把用户贴入的文字打法/B站攻略描述翻译成结构化排轴初始配置。必须严格输出合法 JSON。";
    let roster: Vec<Value> = members
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "valid_ally_targets": m.valid_ally_targets,
            })
        })
        .collect();
    let user = format!(
        "当前队伍名单与可选单拐目标：\n{}\n\n\
用户提供的文字打法/轴描述：\n{}\n\n\
请严格输出以下 JSON（未提及的角色按合理默认填入）：\n\
{{\n\
  \"summary\": \"一句话概括解析出的核心思路\",\n\
  \"policies\": {{\"角色名\": \"E|A|EA|EAA|EEA|EEAA...\"}},\n\
  \"ally_targets\": {{\"有单拐的角色名\": \"队友名\"}},\n\
  \"enemy_target_policy\": \"boss|unbroken|broken|lowest_hp|center\"\n\
}}",
        serde_json::to_string_pretty(&roster).unwrap_or_default(),
        user_text
    );
    let raw = cfg.chat(system, &user, 2048, 0.2)?;
    let parsed = extract_json_block(&raw)?;
    let summary = parsed
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("已解析文字轴")
        .to_string();

    let valid_members: FxHashMap<&str, &[String]> = members
        .iter()
        .map(|m| (m.name.as_str(), m.valid_ally_targets.as_slice()))
        .collect();

    let mut policies = FxHashMap::default();
    if let Some(pm) = parsed.get("policies").and_then(Value::as_object) {
        for (k, v) in pm {
            if valid_members.contains_key(k.as_str()) {
                if let Some(s) = v.as_str() {
                    if let Some(clean) = sanitize_ea_sequence(s) {
                        policies.insert(k.clone(), clean);
                    }
                }
            }
        }
    }
    let mut ally_targets = FxHashMap::default();
    if let Some(am) = parsed.get("ally_targets").and_then(Value::as_object) {
        for (k, v) in am {
            if let Some(allowed) = valid_members.get(k.as_str()) {
                if let Some(tgt) = v.as_str() {
                    if allowed.iter().any(|a| a == tgt) {
                        ally_targets.insert(k.clone(), tgt.to_string());
                    }
                }
            }
        }
    }
    let enemy_target_policy = parsed
        .get("enemy_target_policy")
        .and_then(Value::as_str)
        .filter(|m| matches!(*m, "boss" | "unbroken" | "broken" | "lowest_hp" | "center"))
        .map(ToString::to_string);

    Ok(ParsedTextRotation {
        summary,
        policies,
        ally_targets,
        enemy_target_policy,
    })
}

/// Capability 3: Human-Readable Execution Guide — summarizes a verified Rust timeline and
/// legality audit notices into 3~5 concise, practical Chinese bullets for in-game execution.
pub fn generate_rotation_guide(
    cfg: &LlmConfig,
    sim: &TurnSimulator,
    metrics: &RolloutMetrics,
    audit: &AuditReport,
    policies: &[(String, String)],
    ally_targets: &FxHashMap<String, String>,
    enemy_aim: &str,
) -> Result<String, String> {
    let system = "你是《崩坏：星穹铁道》实战攻略作者。请把排轴模拟器验证通过的时间线总结成 3~5 条简明、可直接实机照抄的操作要点。\
要求：说人话、不要堆砌底层代码名词、突出开局手法、单拐对象、关键留大/破韧节点以及实机注意事项。";

    let mut compact_events: Vec<String> = Vec::new();
    for ev in &sim.turn_log {
        if matches!(ev.action_kind.as_str(), "Basic" | "Skill" | "Ultimate") {
            let tgts = if ev.targets.is_empty() {
                String::new()
            } else {
                format!(" -> {}", ev.targets.join(","))
            };
            compact_events.push(format!(
                "W{} AV={:.1} {} {} (sp={}){}",
                ev.wave, ev.av, ev.actor_name, ev.action_kind, ev.sp_after, tgts
            ));
            if compact_events.len() >= 48 {
                break;
            }
        }
    }
    let actual_sequences: Vec<(String, String)> = policies
        .iter()
        .map(|(n, _)| (n.clone(), format_actual_action_sequence(sim, n)))
        .collect();
    let notices: Vec<&str> = audit.issues.iter().map(|i| i.message.as_str()).collect();
    let payload = json!({
        "victory": metrics.victory,
        "final_av": (metrics.final_av * 100.0).round() / 100.0,
        "final_wave": metrics.final_wave,
        "player_damage": metrics.player_damage.round(),
        "actual_actions": actual_sequences,
        "ally_targets": ally_targets,
        "enemy_target_policy": enemy_aim,
        "audit_passed": audit.passed,
        "audit_notices": notices,
        "timeline_head": compact_events,
    });

    let user = format!(
        "以下是已通过 Rust 引擎与合法性审计的排轴数据（请严格以 `actual_actions` 和 `timeline_head` 的实际执行动作为准，不要编造未出现的战技/普攻），请输出 3~5 条精简的「实机抄作业要点」（直接用编号列表，控制在 250 字以内）：\n{}",
        serde_json::to_string_pretty(&payload).unwrap_or_default()
    );
    cfg.chat(system, &user, 2048, 0.3)
}

pub fn sanitize_ea_sequence(raw: &str) -> Option<String> {
    let s: String = raw
        .trim()
        .to_uppercase()
        .chars()
        .filter(|c| *c == 'E' || *c == 'A')
        .take(6)
        .collect();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Helper to build a `CoachBattleReport` from a completed `TurnSimulator` and its metrics.
pub fn build_coach_report(
    stage_id: i64,
    max_av: f64,
    sim: &TurnSimulator,
    metrics: &RolloutMetrics,
    policies: &[(String, String)],
    ally_targets: &FxHashMap<String, String>,
    enemy_aim: &str,
    valid_targets_by_member: &FxHashMap<String, Vec<String>>,
    audit: &AuditReport,
    history: &[String],
) -> CoachBattleReport {
    let mut ult_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut wave_end_map: std::collections::BTreeMap<i32, f64> = std::collections::BTreeMap::new();
    for ev in &sim.turn_log {
        if ev.action_kind == "Ultimate" {
            *ult_counts.entry(ev.actor_name.clone()).or_insert(0) += 1;
        }
        wave_end_map.insert(ev.wave, (ev.av * 100.0).round() / 100.0);
    }
    // Attribute memosprite damage to its summoner so Remembrance carries (e.g. 长夜月/风堇)
    // show their true team damage share in the AI coach battle report.
    let mut owner_dmg: FxHashMap<String, f64> = FxHashMap::default();
    for (actor, &dmg) in &metrics.by_actor_damage {
        let owner = sim
            .world
            .get_entity(actor)
            .and_then(|e| {
                if e.is_memosprite {
                    e.master_name.clone()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| actor.clone());
        *owner_dmg.entry(owner).or_insert(0.0) += dmg;
    }
    let members: Vec<TeamMemberBrief> = policies
        .iter()
        .map(|(name, pol)| {
            let dmg = owner_dmg.get(name).copied().unwrap_or(0.0);
            let pct = if metrics.player_damage > 0.0 {
                dmg / metrics.player_damage * 100.0
            } else {
                0.0
            };
            let hp = sim
                .world
                .get_entity(name)
                .map(|e| e.current_hp)
                .unwrap_or(0.0);
            let ults = ult_counts.get(name).copied().unwrap_or(0);
            let actual_actions = format_actual_action_sequence(sim, name);
            let skill_locked_after_ult = ults > 0 && !sim.is_skill_usable_ref(name, "Skill02");
            TeamMemberBrief {
                name: name.clone(),
                current_policy: pol.clone(),
                actual_actions,
                skill_locked_after_ult,
                valid_ally_targets: valid_targets_by_member
                    .get(name)
                    .cloned()
                    .unwrap_or_default(),
                current_ally_target: ally_targets.get(name).cloned(),
                damage_pct: pct,
                ult_casts: ults,
                ended_hp: hp,
            }
        })
        .collect();
    let audit_notices = audit
        .issues
        .iter()
        .map(|i| format!("[{}] {}", i.code, i.message))
        .collect();
    CoachBattleReport {
        stage_id,
        max_av,
        victory: metrics.victory,
        final_av: metrics.final_av,
        final_wave: metrics.final_wave,
        player_damage: metrics.player_damage,
        ult_count: metrics.ult_count,
        enemy_target_policy: enemy_aim.to_string(),
        members,
        wave_end_avs: wave_end_map.into_iter().collect(),
        audit_notices,
        history: history.to_vec(),
    }
}

/// Format a character's actual executed turn/ult sequence from `sim.turn_log`
/// (e.g. `E→E→大→A→大→A`), reflecting real `VisibleCondition`/`UsableConditions` enforcement.
pub fn format_actual_action_sequence(sim: &TurnSimulator, actor_name: &str) -> String {
    let mut tokens: Vec<&'static str> = Vec::new();
    for ev in &sim.turn_log {
        if ev.actor_name != actor_name {
            continue;
        }
        match ev.action_kind.as_str() {
            "Basic" => tokens.push("A"),
            "Skill" => {
                if !ev.ability_name.contains("Skill21") && !ev.ability_name.contains("Skill11") {
                    tokens.push("E");
                }
            }
            "Ultimate" => tokens.push("大"),
            _ => {}
        }
    }
    if tokens.is_empty() {
        "-".to_string()
    } else if tokens.len() > 24 {
        format!("{}…({}动)", tokens[..24].join("→"), tokens.len())
    } else {
        tokens.join("→")
    }
}

#[allow(dead_code)]
pub fn dotenv_exists(repo_root: &Path) -> bool {
    repo_root.join(".env").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_dotenv_and_extract_json_block() {
        let mut map = FxHashMap::default();
        parse_dotenv(
            "# comment\nHSR_LLM_BASE_URL=https://example.com\nHSR_LLM_API_KEY=\"sk-123\"\nHSR_LLM_MODEL='ds-v4'\n",
            &mut map,
        );
        assert_eq!(map.get("HSR_LLM_BASE_URL").map(String::as_str), Some("https://example.com"));
        assert_eq!(map.get("HSR_LLM_API_KEY").map(String::as_str), Some("sk-123"));
        assert_eq!(map.get("HSR_LLM_MODEL").map(String::as_str), Some("ds-v4"));

        let wrapped = "思考过程...\n```json\n{\"analysis\": \"ok\", \"candidates\": []}\n```";
        let v = extract_json_block(wrapped).unwrap();
        assert_eq!(v.get("analysis").and_then(Value::as_str), Some("ok"));

        assert_eq!(sanitize_ea_sequence(" eea2 "), Some("EEA".to_string()));
        assert_eq!(sanitize_ea_sequence("xyz"), None);
    }
}
