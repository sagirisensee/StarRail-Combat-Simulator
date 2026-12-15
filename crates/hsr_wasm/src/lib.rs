//! `hsr_wasm` — Pure-Rust WebAssembly combat engine for zero-backend browser / Bilibili Toy deployment.
//!
//! Features:
//! - Zero filesystem IO: loads pruned static JSON chunks produced by `hsr pack-web-data` into
//!   `hsr_data::GameDataLoader::new_memory()`.
//! - Free-run simulation (`simulate_json`) compatible with `web/` frontend `SimulateResponse`.
//! - Stateful interactive manual step (`manual_start_json` / `manual_step_json`) with O(1)
//!   arbitrary-step undo (`manual_undo_json`) powered by `TurnSimulator::clone()`.

use hsr_data::GameDataLoader;
use hsr_kernel::builder::{
    build_battle, BattleSetupSpec, PreBattlePanelStats, TeamMemberSetup,
};
use hsr_kernel::damage::CritMode;
use hsr_kernel::priority_table::ActionKind;
use hsr_kernel::simulator::{TurnEventRecord, TurnSimulator};
use hsr_kernel::status::StatType;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{json, Map, Value};
use wasm_bindgen::prelude::*;

const MAX_UNDO_DEPTH: usize = 128;

#[derive(Clone)]
struct ManualSessionSnapshot {
    sim: TurnSimulator,
    recorded_decisions: Vec<Value>,
    turn_counts: FxHashMap<String, usize>,
    declined_ult_fps: FxHashSet<String>,
    av_budget: f64,
    max_steps: usize,
}

/// Stateful WebAssembly combat engine.
#[wasm_bindgen]
pub struct WasmBattleEngine {
    loader: GameDataLoader,
    loaded_chunks: FxHashSet<String>,
    manual: Option<ManualSessionSnapshot>,
    undo_stack: Vec<ManualSessionSnapshot>,
}

#[wasm_bindgen]
impl WasmBattleEngine {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            loader: GameDataLoader::new_memory(),
            loaded_chunks: FxHashSet::default(),
            manual: None,
            undo_stack: Vec::new(),
        }
    }

    /// Load a pruned web data chunk JSON string (e.g. `core.json`, `equipment.json`,
    /// `relics.json`, `avatars/1005.json`, `stages/420564.json`).
    /// Returns the total number of indexed abilities after merging.
    pub fn load_chunk(&mut self, chunk_id: &str, json_text: &str) -> Result<usize, JsValue> {
        self.load_chunk_inner(chunk_id, json_text)
            .map_err(|e| JsValue::from_str(&e))
    }

    /// Check whether a chunk ID has already been loaded into this engine instance.
    pub fn has_chunk(&self, chunk_id: &str) -> bool {
        self.loaded_chunks.contains(chunk_id)
    }

    /// Return engine status JSON (`loaded_chunks`, `abilities_indexed`, `undo_depth`).
    pub fn stats_json(&self) -> String {
        let abilities = self
            .loader
            .ability_index
            .as_ref()
            .map(|a| a.abilities.len())
            .unwrap_or(0);
        let mut chunks: Vec<&String> = self.loaded_chunks.iter().collect();
        chunks.sort();
        json!({
            "status": "ok",
            "mode": "wasm",
            "abilities_indexed": abilities,
            "loaded_chunks": chunks,
            "undo_depth": self.undo_stack.len(),
        })
        .to_string()
    }

    /// Run a complete free-run simulation and return JSON summary + timeline.
    pub fn simulate_json(&mut self, request_json: &str) -> Result<String, JsValue> {
        self.simulate_inner(request_json)
            .map(|v| v.to_string())
            .map_err(|e| JsValue::from_str(&e))
    }

    /// Start a stateful manual battle session and advance until the first player decision
    /// (or battle end). Resets the undo stack.
    pub fn manual_start_json(&mut self, request_json: &str) -> Result<String, JsValue> {
        self.manual_start_inner(request_json)
            .map(|v| v.to_string())
            .map_err(|e| JsValue::from_str(&e))
    }

    /// Apply one manual decision (`{"kind":"turn","action":"skill"|"basic","target":...}` or
    /// `{"kind":"ult","casts":[...]}` or `{"kind":"auto_finish"}`) and advance to the next prompt.
    /// Automatically pushes a `TurnSimulator::clone()` snapshot onto the undo stack first.
    pub fn manual_step_json(&mut self, decision_json: &str) -> Result<String, JsValue> {
        self.manual_step_inner(decision_json)
            .map(|v| v.to_string())
            .map_err(|e| JsValue::from_str(&e))
    }

    /// Undo `steps` manual decisions (default 1) using the `TurnSimulator::clone()` undo stack.
    pub fn manual_undo_json(&mut self, steps: usize) -> Result<String, JsValue> {
        self.manual_undo_inner(steps.max(1))
            .map(|v| v.to_string())
            .map_err(|e| JsValue::from_str(&e))
    }
}

impl Default for WasmBattleEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmBattleEngine {
    pub fn load_chunk_inner(&mut self, chunk_id: &str, json_text: &str) -> Result<usize, String> {
        if self.loaded_chunks.contains(chunk_id) {
            return Ok(self
                .loader
                .ability_index
                .as_ref()
                .map(|a| a.abilities.len())
                .unwrap_or(0));
        }
        self.loader
            .load_web_chunk_bytes(json_text.as_bytes())
            .map_err(|e| format!("load_chunk({chunk_id}): {e}"))?;
        self.loaded_chunks.insert(chunk_id.to_string());
        Ok(self
            .loader
            .ability_index
            .as_ref()
            .map(|a| a.abilities.len())
            .unwrap_or(0))
    }

    pub fn simulate_inner(&mut self, request_json: &str) -> Result<Value, String> {
        let body: Value =
            serde_json::from_str(request_json).map_err(|e| format!("invalid request JSON: {e}"))?;
        let (spec, av_budget, max_steps) = parse_battle_request(&body, true)?;
        let mut sim = build_battle(&mut self.loader, &spec)?;
        let summary = sim.run_until_av(av_budget, max_steps)?;

        let enemy_names = collect_enemy_names(&sim);
        let mut per_member_damage: Map<String, Value> = Map::new();
        let mut dmg_acc: FxHashMap<String, f64> = FxHashMap::default();
        for ev in &sim.turn_log {
            if !enemy_names.contains(&ev.actor_name) && ev.damage_dealt > 0.0 {
                *dmg_acc.entry(ev.actor_name.clone()).or_insert(0.0) += ev.damage_dealt;
            }
        }
        for (k, v) in dmg_acc {
            per_member_damage.insert(k, json!(round2(v)));
        }

        let timeline: Vec<Value> = sim
            .turn_log
            .iter()
            .enumerate()
            .map(|(i, rec)| format_turn_record(i + 1, rec, &enemy_names))
            .collect();

        let final_av = round2(sim.world.current_av);
        let final_cycle = sim.current_cycle();
        let cleared = !has_living_side(&sim, true);
        let team_wiped = !has_living_side(&sim, false);

        Ok(json!({
            "mode": "wasm",
            "stage_id": spec.stage_id,
            "cleared": cleared,
            "team_wiped": team_wiped,
            "final_av": final_av,
            "final_cycle": final_cycle,
            "final_wave": sim.world.current_wave,
            "total_turns": summary.total_turns,
            "total_damage": round2(summary.total_damage),
            "per_member_damage": Value::Object(per_member_damage),
            "timeline": timeline,
            "state": build_manual_state_json(&sim, None),
        }))
    }

    pub fn manual_start_inner(&mut self, request_json: &str) -> Result<Value, String> {
        let body: Value =
            serde_json::from_str(request_json).map_err(|e| format!("invalid request JSON: {e}"))?;
        let (spec, av_budget, max_steps) = parse_battle_request(&body, false)?;
        let mut sim = build_battle(&mut self.loader, &spec)?;
        if !sim.battle_started {
            sim.start_battle(false)?;
        }
        let mut sess = ManualSessionSnapshot {
            sim,
            recorded_decisions: Vec::new(),
            turn_counts: FxHashMap::default(),
            declined_ult_fps: FxHashSet::default(),
            av_budget,
            max_steps,
        };
        self.undo_stack.clear();
        let prompt = advance_until_prompt(&mut sess)?;
        let resp = build_manual_response(&sess, prompt, self.undo_stack.len());
        self.manual = Some(sess);
        Ok(resp)
    }

    pub fn manual_step_inner(&mut self, decision_json: &str) -> Result<Value, String> {
        let decision: Value = serde_json::from_str(decision_json)
            .map_err(|e| format!("invalid decision JSON: {e}"))?;
        let Some(mut sess) = self.manual.take() else {
            return Err("no active manual session; call manual_start_json first".to_string());
        };

        // Save snapshot for O(1) undo via TurnSimulator::clone()
        if self.undo_stack.len() >= MAX_UNDO_DEPTH {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(sess.clone());

        let kind = decision
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("turn");

        let res = (|| -> Result<Value, String> {
            match kind {
                "auto_finish" => {
                    sess.sim.auto_ult = true;
                    if sess.sim.world.current_turn_entity.is_some() {
                        sess.sim.execute_current_turn(None, None)?;
                    }
                    let _ = sess.sim.run_until_av(sess.av_budget, sess.max_steps)?;
                    sess.recorded_decisions.push(decision.clone());
                    Ok(build_manual_response(&sess, None, self.undo_stack.len()))
                }
                "ult" => {
                    let casts = decision
                        .get("casts")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if casts.is_empty() {
                        let fp = current_ult_window_fp(&sess.sim);
                        if !fp.is_empty() {
                            sess.declined_ult_fps.insert(fp);
                        }
                    } else {
                        for cast in &casts {
                            let actor = cast.get("actor").and_then(Value::as_str).unwrap_or("");
                            let tgt_opt = cast
                                .get("target")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(|s| vec![s.to_string()]);
                            if !actor.is_empty() && sess.sim.can_cast_ultimate(actor) {
                                let _ = sess.sim.cast_ultimate(actor, tgt_opt)?;
                            }
                        }
                    }
                    sess.recorded_decisions.push(decision.clone());
                    let prompt = advance_until_prompt(&mut sess)?;
                    Ok(build_manual_response(&sess, prompt, self.undo_stack.len()))
                }
                "turn" => {
                    let actor = sess
                        .sim
                        .world
                        .current_turn_entity
                        .clone()
                        .ok_or_else(|| "no active player turn".to_string())?;
                    let raw_act = decision
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("basic")
                        .to_ascii_lowercase();
                    let can_skill = sess.sim.world.can_consume_sp_with_boost(&actor, 1);
                    let act_kind = if matches!(raw_act.as_str(), "skill" | "e") && can_skill {
                        ActionKind::Skill
                    } else {
                        ActionKind::Basic
                    };
                    let tgt = decision
                        .get("target")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| vec![s.to_string()]);
                    sess.sim.execute_current_turn(Some(act_kind), tgt)?;
                    *sess.turn_counts.entry(actor).or_insert(0) += 1;
                    sess.recorded_decisions.push(decision.clone());
                    let prompt = advance_until_prompt(&mut sess)?;
                    Ok(build_manual_response(&sess, prompt, self.undo_stack.len()))
                }
                other => Err(format!("unsupported manual decision kind: {other}")),
            }
        })();

        match res {
            Ok(resp) => {
                self.manual = Some(sess);
                Ok(resp)
            }
            Err(e) => {
                if let Some(prev) = self.undo_stack.pop() {
                    self.manual = Some(prev);
                }
                Err(e)
            }
        }
    }

    pub fn manual_undo_inner(&mut self, steps: usize) -> Result<Value, String> {
        if self.undo_stack.is_empty() {
            return Err("undo stack is empty".to_string());
        }
        let mut restored = None;
        for _ in 0..steps {
            if let Some(snap) = self.undo_stack.pop() {
                restored = Some(snap);
            } else {
                break;
            }
        }
        let mut sess = restored.ok_or_else(|| "nothing to undo".to_string())?;
        let prompt = advance_until_prompt(&mut sess)?;
        let resp = build_manual_response(&sess, prompt, self.undo_stack.len());
        self.manual = Some(sess);
        Ok(resp)
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn collect_enemy_names(sim: &TurnSimulator) -> FxHashSet<String> {
    sim.world
        .entities
        .iter()
        .filter(|e| e.is_enemy)
        .map(|e| e.name.clone())
        .collect()
}

fn has_living_side(sim: &TurnSimulator, enemy: bool) -> bool {
    sim.world.entities.iter().any(|e| {
        e.is_enemy == enemy
            && !e.is_countdown
            && !e.is_battle_event
            && !e.is_stage_controller
            && (e.current_hp > 0.0 || e.is_infinite_hp)
    })
}

fn ready_ult_allies(sim: &TurnSimulator) -> Vec<(String, f64, f64)> {
    sim.world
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
        .collect()
}

fn current_ult_window_fp(sim: &TurnSimulator) -> String {
    let ready = ready_ult_allies(sim);
    if ready.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = ready
        .iter()
        .map(|(n, en, _)| format!("{n}@{en:.1}"))
        .collect();
    format!("{}:{:.2}:{}", sim.turn_log.len(), sim.world.current_av, parts.join(","))
}

fn advance_until_prompt(sess: &mut ManualSessionSnapshot) -> Result<Option<Value>, String> {
    let mut safety = 0usize;
    while safety < 512 {
        safety += 1;
        if !has_living_side(&sess.sim, true)
            || !has_living_side(&sess.sim, false)
            || sess.sim.turn_log.len() >= sess.max_steps
        {
            return Ok(None);
        }

        // Check for ready ultimate window
        let ready = ready_ult_allies(&sess.sim);
        if !ready.is_empty() {
            let fp = current_ult_window_fp(&sess.sim);
            if !sess.declined_ult_fps.contains(&fp) {
                let enemies: Vec<String> = sess
                    .sim
                    .world
                    .entities
                    .iter()
                    .filter(|e| {
                        e.is_enemy
                            && !e.is_countdown
                            && !e.is_battle_event
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                    })
                    .map(|e| e.name.clone())
                    .collect();
                let ready_json: Vec<Value> = ready
                    .into_iter()
                    .map(|(actor, energy, max_energy)| {
                        json!({
                            "actor": actor,
                            "energy": round1(energy),
                            "max_energy": round1(max_energy),
                            "target_side": "enemy",
                            "candidates": enemies,
                        })
                    })
                    .collect();
                return Ok(Some(json!({
                    "kind": "ultimate_window",
                    "window": "after_action",
                    "window_label": "可插队终结技窗口",
                    "turn_actor": sess.sim.world.current_turn_entity.clone().unwrap_or_default(),
                    "trigger_actor": "",
                    "ready_ults": ready_json,
                })));
            }
        }

        if sess.sim.world.current_turn_entity.is_none() {
            let next_av = sess.sim.peek_landing_av();
            if next_av > sess.av_budget + 1e-6 {
                return Ok(None);
            }
            for _ in 0..16 {
                if sess.sim.world.current_turn_entity.is_some()
                    || !has_living_side(&sess.sim, true)
                    || !has_living_side(&sess.sim, false)
                {
                    break;
                }
                if sess.sim.advance_to_next_turn()?.is_none() {
                    break;
                }
            }
        }

        let Some(actor_name) = sess.sim.world.current_turn_entity.clone() else {
            return Ok(None);
        };

        let is_player_actor = sess
            .sim
            .world
            .get_entity(&actor_name)
            .map(|e| {
                !e.is_enemy
                    && !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_stage_controller
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
            })
            .unwrap_or(false);

        if is_player_actor {
            let can_skill = sess.sim.world.can_consume_sp_with_boost(&actor_name, 1);
            let enemies: Vec<String> = sess
                .sim
                .world
                .entities
                .iter()
                .filter(|e| {
                    e.is_enemy
                        && !e.is_countdown
                        && !e.is_battle_event
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                })
                .map(|e| e.name.clone())
                .collect();
            let turn_index = sess.turn_counts.get(&actor_name).copied().unwrap_or(0) + 1;
            return Ok(Some(json!({
                "kind": "turn_action",
                "actor": actor_name,
                "is_natural_turn": true,
                "sp_cost": 1,
                "can_skill": can_skill,
                "skill_target_side": "enemy",
                "skill_targets": enemies,
                "basic_target_side": "enemy",
                "basic_targets": enemies,
                "turn_index": turn_index,
            })));
        }

        // Auto-step enemy / countdown / battle event / dead entity
        sess.sim.execute_current_turn(None, None)?;
    }
    Ok(None)
}

fn build_manual_response(
    sess: &ManualSessionSnapshot,
    prompt: Option<Value>,
    undo_depth: usize,
) -> Value {
    let status = if prompt.is_some() {
        "awaiting_decision"
    } else {
        "finished"
    };
    json!({
        "status": status,
        "state": build_manual_state_json(&sess.sim, prompt),
        "decisions_consumed": sess.recorded_decisions.len(),
        "recorded_decisions": sess.recorded_decisions,
        "undo_depth": undo_depth,
    })
}

fn build_manual_state_json(sim: &TurnSimulator, prompt: Option<Value>) -> Value {
    let enemy_names = collect_enemy_names(sim);
    let active_name = sim
        .world
        .current_turn_entity
        .clone()
        .unwrap_or_default();

    let mut allies = Vec::new();
    let mut enemies = Vec::new();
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

        let mut mods = Vec::new();
        for uid in sim.world.modifier_engine.get_owner_modifier_uids(&e.name, None) {
            if let Some(m) = sim.world.modifier_engine.get_modifier(uid) {
                if !m.destroyed {
                    mods.push(json!({
                        "name": m.name,
                        "layer": m.layer,
                        "max_layer": m.max_layer,
                        "life_time": m.life_time.map(round1),
                        "caster": m.caster_id,
                    }));
                }
            }
        }
        let max_hp = sim
            .world
            .calculate_entity_stat_ref(&e.name, StatType::MaxHpPercent, false, None)
            .max(e.base_max_hp)
            .max(1.0);

        if e.is_enemy {
            if alive {
                enemies.push(json!({
                    "name": e.name,
                    "is_boss": e.is_boss,
                    "alive": alive,
                    "current_hp": round1(e.current_hp),
                    "max_hp": round1(max_hp),
                    "shield": round1(e.shield),
                    "current_toughness": round1(e.current_toughness),
                    "max_toughness": round1(e.max_toughness),
                    "is_broken": e.is_broken,
                    "weaknesses": e.weaknesses,
                    "speed": round2(eff_spd),
                    "remaining_av": if rem_av < 1e8 { Some(round2(rem_av)) } else { None },
                    "modifiers": mods,
                }));
            }
        } else {
            allies.push(json!({
                "name": e.name,
                "avatar_id": e.avatar_id,
                "element": if e.element.is_empty() { "Physical" } else { e.element.as_str() },
                "path": if e.path.is_empty() { "Warrior" } else { e.path.as_str() },
                "is_memosprite": e.is_memosprite,
                "master_name": e.master_name,
                "alive": alive,
                "current_hp": round1(e.current_hp),
                "max_hp": round1(max_hp),
                "shield": round1(e.shield),
                "energy": round1(e.energy),
                "max_energy": round1(e.max_energy),
                "can_ult": alive && sim.can_cast_ultimate(&e.name),
                "speed": round2(eff_spd),
                "remaining_av": if rem_av < 1e8 { Some(round2(rem_av)) } else { None },
                "modifiers": mods,
            }));
        }
    }

    action_bar.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let action_bar_json: Vec<Value> = action_bar.into_iter().map(|(_, _, v)| v).collect();

    let timeline: Vec<Value> = sim
        .turn_log
        .iter()
        .enumerate()
        .map(|(i, rec)| format_turn_record(i + 1, rec, &enemy_names))
        .collect();
    let total_damage: f64 = sim
        .turn_log
        .iter()
        .filter(|r| !enemy_names.contains(&r.actor_name))
        .map(|r| r.damage_dealt)
        .sum();

    json!({
        "av": round2(sim.world.current_av),
        "cycle": sim.current_cycle(),
        "wave": sim.world.current_wave,
        "sp": sim.world.sp.current_sp,
        "max_sp": sim.world.sp.max_sp,
        "elation_points": round1(sim.world.elation_points),
        "in_elation_time": sim.world.in_elation_time,
        "total_damage": round2(total_damage),
        "cleared": !has_living_side(sim, true),
        "team_wiped": !has_living_side(sim, false),
        "active_actor": active_name,
        "allies": allies,
        "enemies": enemies,
        "action_bar": action_bar_json,
        "timeline": timeline,
        "prompt": prompt,
    })
}

fn format_turn_record(
    seq: usize,
    rec: &TurnEventRecord,
    enemy_names: &FxHashSet<String>,
) -> Value {
    let is_enemy = enemy_names.contains(&rec.actor_name);
    let is_system =
        rec.actor_name.starts_with("__") || rec.actor_name.starts_with("BattleEvent_");
    let side = if is_system {
        "system"
    } else if is_enemy {
        "enemy"
    } else {
        "ally"
    };
    json!({
        "seq": seq,
        "av": round2(rec.av),
        "cycle": rec.cycle,
        "wave": rec.wave,
        "side": side,
        "actor": rec.actor_name,
        "is_enemy": is_enemy,
        "is_ult": rec.action_kind == "Ultimate",
        "action_type": rec.action_kind,
        "skill_id": 0,
        "skill_name": rec.ability_name,
        "damage": round2(rec.damage_dealt),
        "sp_after": rec.sp_after,
    })
}

fn parse_battle_request(
    body: &Value,
    auto_ult_default: bool,
) -> Result<(BattleSetupSpec, f64, usize), String> {
    let stage_id = body
        .get("stage_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "missing stage_id".to_string())?;

    let raw_team = body
        .get("pre_battle_team")
        .or_else(|| body.get("team"))
        .and_then(Value::as_array)
        .ok_or_else(|| "missing pre_battle_team / team array".to_string())?;

    let plan_members: FxHashMap<String, &Value> = body
        .get("plan")
        .and_then(|p| p.get("members"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.get("member")
                        .and_then(Value::as_str)
                        .map(|n| (n.to_string(), m))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut team = Vec::with_capacity(raw_team.len());
    for (idx, item) in raw_team.iter().enumerate() {
        let avatar_id = item
            .get("avatar_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("team[{idx}] missing avatar_id"))?;
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("UID_{avatar_id}"));
        let level = item.get("level").and_then(Value::as_i64).unwrap_or(80);
        let promotion = item.get("promotion").and_then(Value::as_i64);
        let eidolon = item
            .get("eidolon")
            .or_else(|| item.get("rank"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let enhanced = item
            .get("enhanced")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let light_cone_id = item
            .get("light_cone_id")
            .or_else(|| item.get("equipment_id"))
            .and_then(Value::as_i64)
            .filter(|&id| id > 0);
        let light_cone_level = item
            .get("light_cone_level")
            .and_then(Value::as_i64)
            .unwrap_or(80);
        let light_cone_superimposition = item
            .get("light_cone_superimposition")
            .or_else(|| item.get("superimposition"))
            .and_then(Value::as_i64)
            .unwrap_or(1);

        let mut relic_sets = Vec::new();
        if let Some(arr) = item.get("relic_sets").and_then(Value::as_array) {
            for r in arr {
                if let Some(pair) = r.as_array() {
                    if pair.len() >= 2 {
                        if let (Some(sid), Some(cnt)) = (pair[0].as_i64(), pair[1].as_i64()) {
                            relic_sets.push((sid, cnt));
                        }
                    }
                } else if let (Some(sid), Some(cnt)) = (
                    r.get("set_id").and_then(Value::as_i64),
                    r.get("count").or_else(|| r.get("pieces")).and_then(Value::as_i64),
                ) {
                    relic_sets.push((sid, cnt));
                }
            }
        }

        let policy = plan_members
            .get(&name)
            .and_then(|m| m.get("rotation"))
            .and_then(Value::as_str)
            .or_else(|| item.get("policy").and_then(Value::as_str))
            .unwrap_or("E")
            .to_string();

        let pre_battle_panel = item
            .get("stats")
            .or_else(|| item.get("pre_battle_stats"))
            .and_then(Value::as_object)
            .map(|obj| {
                let mut raw = FxHashMap::default();
                for (k, v) in obj {
                    if let Some(n) = v.as_f64() {
                        raw.insert(k.clone(), n);
                    }
                }
                PreBattlePanelStats::from_map(raw)
            });

        team.push(TeamMemberSetup {
            avatar_id,
            name,
            level,
            promotion,
            eidolon,
            enhanced,
            light_cone_id,
            light_cone_level,
            light_cone_promotion: None,
            light_cone_superimposition,
            relic_sets,
            skill_levels: FxHashMap::default(),
            skill_tree: FxHashMap::default(),
            disabled_traces: Vec::new(),
            pre_battle_panel,
            policy,
            ..Default::default()
        });
    }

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
        initial_sp: body
            .get("initial_sp")
            .and_then(Value::as_i64)
            .unwrap_or(3) as i32,
        initial_energies: FxHashMap::default(),
        override_initial_hps: FxHashMap::default(),
        auto_ult: body
            .get("auto_ult")
            .and_then(Value::as_bool)
            .unwrap_or(auto_ult_default),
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
    Ok((spec, av_budget, max_steps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wasm_engine_chunk_stats_and_validation() {
        let mut engine = WasmBattleEngine::new();
        let chunk = json!({
            "excel_rows": {
                "AvatarBreakDamage.json": [
                    {"Level": 80, "BreakBaseDamage": {"Value": 3767.5535}}
                ]
            },
            "abilities": {
                "Wasm_Test_Ability": { "Name": "Wasm_Test_Ability", "OnStart": [] }
            }
        });
        let cnt = engine
            .load_chunk_inner("core", &chunk.to_string())
            .expect("load core chunk");
        assert_eq!(cnt, 1);
        assert!(engine.has_chunk("core"));
        let stats: Value = serde_json::from_str(&engine.stats_json()).expect("valid stats json");
        assert_eq!(stats["mode"], "wasm");
        assert_eq!(stats["abilities_indexed"], 1);
        assert!(engine.manual_undo_inner(1).is_err());
    }
}
