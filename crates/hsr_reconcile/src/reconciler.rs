//! Pure-Rust V2 battle-log reconciliation runner (`reconcile_case_with_loader`).
//!
//! Drives `hsr_kernel::TurnSimulator` directly along a parsed Veritas V2 JSONL
//! timeline using `hsr_data::GameDataLoader` + `hsr_kernel::builder::build_battle`
//! with zero Python dependencies.

use crate::oracle::{extract_full_oracles, FullV2Oracles};
use crate::triage::{classify_report, ReconcileReport, TriageResult, TurnDiff};
use crate::v2_log::{parse_v2_log, PreBattleAvatar, V2BattleLog};
use hsr_data::GameDataLoader;
use hsr_kernel::builder::{
    build_battle_with_hook, BattleSetupSpec, PreBattlePanelStats, TeamMemberSetup,
};
use hsr_kernel::damage::CritMode;
use hsr_kernel::diag::{filter_damage_diag_by_av, sorted_unhandled_tasks, DamageDiagRecord};
use hsr_kernel::priority_table::ActionKind;
use hsr_kernel::simulator::TurnSimulator;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ReconcileOptions {
    pub verbose: bool,
    pub max_steps: usize,
    pub av_budget_override: Option<f64>,
    pub inspect_av: Option<f64>,
    pub av_window: f64,
    pub show_timeline: bool,
    pub stop_on_av_drift: bool,
    pub av_drift_tol: f64,
    pub dump_snapshot: Option<std::path::PathBuf>,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            verbose: false,
            max_steps: 1600,
            av_budget_override: None,
            inspect_av: None,
            av_window: 0.05,
            show_timeline: false,
            stop_on_av_drift: true,
            av_drift_tol: 0.015,
            dump_snapshot: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AvDriftInfo {
    pub actor: String,
    pub kind: String,
    pub turn_idx: usize,
    pub gt_av: f64,
    pub rs_av: f64,
    pub delta_av: f64,
    pub tol: f64,
    pub delays: Vec<(f64, String, f64, f64, String, String, Vec<String>)>,
}

#[derive(Debug, Clone, Default)]
pub struct InspectData {
    pub rs_hits: Vec<DamageDiagRecord>,
    pub gt_hits: Vec<(f64, String, String, String, bool, f64)>,
    pub delays: Vec<(f64, String, f64, f64, String, String, Vec<String>)>,
    pub debuffs: Vec<(f64, String, String, String)>,
    pub entity_mods: Vec<(String, Vec<(String, i32, i32)>)>,
}

#[derive(Debug, Clone)]
pub struct ReconcileOutcome {
    pub log_name: String,
    pub stage_id: i64,
    pub gt_total: f64,
    pub sim_total: f64,
    pub av_budget: f64,
    pub rs_final_av: f64,
    pub sim_ms: f64,
    pub total_s: f64,
    pub diff_rows: Vec<(f64, f64, f64, f64)>,
    pub av_drift: Option<AvDriftInfo>,
    pub report: ReconcileReport,
    pub triage: TriageResult,
    pub inspect: InspectData,
}

impl ReconcileOutcome {
    pub fn is_pass(&self) -> bool {
        self.av_drift.is_none()
            && self.report.total_err < 1e-6
            && self.report.max_turn_err < 1e-6
    }
}

fn build_team_member_setup(
    av: &PreBattleAvatar,
    oracles: &FullV2Oracles,
    _loader: &mut GameDataLoader,
) -> TeamMemberSetup {
    let skill_levels: FxHashMap<String, i64> = FxHashMap::default();
    let skill_tree: FxHashMap<i64, i64> = av.skill_tree.iter().map(|(&k, &v)| (k, v as i64)).collect();

    let mut panel_map = av.panel_stats.clone();
    if !panel_map.contains_key("MaxHP") && av.max_hp > 0.0 {
        panel_map.insert("MaxHP".to_string(), av.max_hp);
    }
    if !panel_map.contains_key("Attack") && av.attack > 0.0 {
        panel_map.insert("Attack".to_string(), av.attack);
    }
    if !panel_map.contains_key("Defence") && av.defence > 0.0 {
        panel_map.insert("Defence".to_string(), av.defence);
    }
    if !panel_map.contains_key("Speed") && av.speed > 0.0 {
        panel_map.insert("Speed".to_string(), av.speed);
    }
    if !panel_map.contains_key("CriticalChance") && av.crit_rate > 0.0 {
        panel_map.insert("CriticalChance".to_string(), av.crit_rate);
    }
    if !panel_map.contains_key("CriticalDamage") && av.crit_dmg > 0.0 {
        panel_map.insert("CriticalDamage".to_string(), av.crit_dmg);
    }
    if let (Some(&be_raw), Some(&be_disp)) = (
        panel_map.get("BreakDamageAddedRatioBase"),
        panel_map.get("BreakDamageAddedRatio"),
    ) {
        if (be_raw - be_disp).abs() >= 1e-3 {
            panel_map.insert("BreakDamageAddedRatioBase".to_string(), be_disp);
        }
    } else if !panel_map.contains_key("BreakDamageAddedRatioBase")
        && !panel_map.contains_key("BreakDamageAddedRatio")
        && av.break_effect > 0.0
    {
        panel_map.insert("BreakDamageAddedRatio".to_string(), av.break_effect);
    }
    if !panel_map.contains_key("SPRatio") && av.energy_regen_rate > 0.0 {
        panel_map.insert("SPRatio".to_string(), av.energy_regen_rate);
    }
    if !panel_map.contains_key("StatusProbability") && av.effect_hit_rate > 0.0 {
        panel_map.insert("StatusProbability".to_string(), av.effect_hit_rate);
    }
    if !panel_map.contains_key("StatusResistance") && av.effect_res > 0.0 {
        panel_map.insert("StatusResistance".to_string(), av.effect_res);
    }
    if !panel_map.contains_key("HealRatio") && av.outgoing_healing > 0.0 {
        panel_map.insert("HealRatio".to_string(), av.outgoing_healing);
    }
    if !panel_map.contains_key("ElationDamageAddedRatio") && av.elation > 0.0 {
        panel_map.insert("ElationDamageAddedRatio".to_string(), av.elation);
    }

    let enhanced = av.enhanced_id > 0 || oracles.enhanced_avatars.contains(&av.uid);
    let display_name = oracles
        .player_uid_to_name
        .get(&av.uid)
        .cloned()
        .unwrap_or_else(|| av.name.clone());

    let initial_energy = oracles
        .initial_energies
        .get(&display_name)
        .or_else(|| oracles.initial_energies.get(&av.name))
        .copied();

    TeamMemberSetup {
        avatar_id: av.uid,
        name: display_name.clone(),
        level: if av.level > 0 { av.level as i64 } else { 80 },
        promotion: Some(if av.promotion > 0 {
            av.promotion as i64
        } else {
            6
        }),
        eidolon: av.rank as i64,
        enhanced,
        light_cone_id: if av.light_cone_id > 0 {
            Some(av.light_cone_id)
        } else {
            None
        },
        light_cone_level: if av.light_cone_level > 0 {
            av.light_cone_level as i64
        } else {
            80
        },
        light_cone_promotion: Some(if av.light_cone_promotion > 0 {
            av.light_cone_promotion as i64
        } else {
            6
        }),
        light_cone_superimposition: if av.light_cone_rank > 0 {
            av.light_cone_rank as i64
        } else {
            1
        },
        relic_sets: av.relic_sets_raw.clone(),
        skill_levels,
        skill_tree,
        disabled_traces: Vec::new(),
        pre_battle_panel: if panel_map.is_empty() {
            None
        } else {
            Some(PreBattlePanelStats::from_map(panel_map))
        },
        initial_energy,
        initial_hp: None,
        policy: "E".to_string(),
        default_ally_target: None,
    }
}

fn is_enemy_entity_name(sim: &TurnSimulator, enemy_names: &mut FxHashSet<String>, nm: &str) -> bool {
    if enemy_names.contains(nm) {
        return true;
    }
    if let Some(e) = sim.world.entities.iter().find(|e| e.name == nm) {
        if e.is_enemy {
            enemy_names.insert(nm.to_string());
            return true;
        }
    }
    false
}

/// Build a pure-Rust free-run `BattleSetupSpec` (plus the log's `final_av`)
/// directly from a Veritas V2 JSONL battle log.
///
/// Reuses the exact pre-battle team, panels, relics, light cones, skill trees,
/// stage, technique users, and maze buffs observed in the log, configured for
/// autonomous free-run simulation (`auto_ult: true`, `defer_opening_drain: false`,
/// `crit_mode: Some(CritMode::Expected)`).
pub fn build_freerun_spec_from_v2_log(
    loader: &mut GameDataLoader,
    log_path: &Path,
) -> Result<(BattleSetupSpec, f64), String> {
    let log_name = log_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.jsonl");
    let log: V2BattleLog =
        parse_v2_log(log_path).map_err(|e| format!("parse_v2_log({log_name}): {e}"))?;
    let oracles = extract_full_oracles(loader, &log)?;

    let team: Vec<TeamMemberSetup> = log
        .pre_battle_team
        .iter()
        .map(|av| build_team_member_setup(av, &oracles, loader))
        .collect();

    let spec = BattleSetupSpec {
        stage_id: log.meta.stage_id,
        team,
        technique_users: oracles.technique_users.clone(),
        extra_maze_buff_ids: oracles.auto_extra_maze_buff_ids.clone(),
        initial_sp: 3,
        initial_energies: oracles.initial_energies.clone(),
        override_initial_hps: FxHashMap::default(),
        auto_ult: true,
        crit_mode: Some(CritMode::Expected),
        team_leader: oracles.team_leader.clone(),
        entry_element: oracles.entry_element.clone(),
        entry_toughness: oracles.entry_toughness,
        defer_opening_drain: false,
    };

    Ok((spec, oracles.final_av))
}

/// Reconcile a single Veritas V2 JSONL battle log using a pre-loaded `GameDataLoader`.
pub fn reconcile_case_with_loader(
    loader: &mut GameDataLoader,
    log_path: &Path,
    opts: &ReconcileOptions,
) -> Result<ReconcileOutcome, String> {
    let t0 = Instant::now();
    let log_name = log_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.jsonl")
        .to_string();

    let log: V2BattleLog =
        parse_v2_log(log_path).map_err(|e| format!("parse_v2_log({log_name}): {e}"))?;
    let mut oracles = extract_full_oracles(loader, &log)?;

    let team: Vec<TeamMemberSetup> = log
        .pre_battle_team
        .iter()
        .map(|av| build_team_member_setup(av, &oracles, loader))
        .collect();

    let initial_sp = 3i32;

    let spec = BattleSetupSpec {
        stage_id: log.meta.stage_id,
        team,
        technique_users: oracles.technique_users.clone(),
        extra_maze_buff_ids: oracles.auto_extra_maze_buff_ids.clone(),
        initial_sp,
        initial_energies: oracles.initial_energies.clone(),
        override_initial_hps: FxHashMap::default(),
        auto_ult: false,
        crit_mode: Some(CritMode::Always),
        team_leader: oracles.team_leader.clone(),
        entry_element: oracles.entry_element.clone(),
        entry_toughness: oracles.entry_toughness,
        defer_opening_drain: true,
    };

    let turn_total = oracles.replay_plan.turn_meta.len();
    let ults_total = oracles
        .replay_plan
        .ult_queue
        .iter()
        .filter(|u| u.kind == "ult")
        .count();

    let mut enemy_names: FxHashSet<String> = oracles.enemy_uid_map.values().cloned().collect();
    let trace_enabled = opts.inspect_av.is_some() || opts.verbose || opts.stop_on_av_drift;
    // Defer crit_oracle until after OnEnterBattle so pre-battle technique damage (e.g. Sparxie Maze)
    // does not consume GT OnDamage crit entries (matches scripts/rust_reconcile.py).
    let saved_crit_oracle = std::mem::take(&mut oracles.oracle_state.crit_oracle_queues);

    let mut sim = build_battle_with_hook(
        loader,
        &spec,
        Some(|sim: &mut TurnSimulator| {
            // Attach oracles and plans before Phase 5 (techniques / OnEnterBattle / av=0.0 drain).
            sim.enemy_target_plan = oracles.oracle_state.enemy_target_plan.clone();
            sim.world.oracle = std::mem::take(&mut oracles.oracle_state);
            sim.world.record_break_damage = oracles.has_break_in_log;
            if !oracles.enemy_attack_skip_plan.is_empty() {
                sim.set_enemy_attack_skip_plan(std::mem::take(&mut oracles.enemy_attack_skip_plan));
            }
            if !oracles.enemy_windwalk_names.is_empty() || !oracles.enemy_windwalk_events.is_empty()
            {
                sim.set_enemy_windwalk_plan(
                    std::mem::take(&mut oracles.enemy_windwalk_names),
                    std::mem::take(&mut oracles.enemy_windwalk_events),
                );
            }
            if !oracles.battle_event_action_plan.is_empty() {
                sim.set_battle_event_action_plan(std::mem::take(
                    &mut oracles.battle_event_action_plan,
                ));
            }
            if !oracles.replay_aha_plan.is_empty() {
                sim.set_replay_aha_plan(std::mem::take(&mut oracles.replay_aha_plan));
            }
            sim.set_replay_plan(std::mem::take(&mut oracles.replay_plan));
            if trace_enabled {
                sim.world.diag.trace_enabled = true;
            }
        }),
    )?;

    let mut player_actors: FxHashSet<String> = FxHashSet::default();
    let mut countdown_names: FxHashSet<String> = FxHashSet::default();
    let mut battle_event_names: FxHashSet<String> = FxHashSet::default();
    let mut servant_to_master: FxHashMap<String, String> = FxHashMap::default();

    for e in &sim.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.clone());
        } else if e.is_countdown {
            countdown_names.insert(e.name.clone());
        } else if e.is_battle_event {
            battle_event_names.insert(e.name.clone());
        } else if e.is_memosprite {
            if let Some(m) = e.master_name.as_ref() {
                servant_to_master.insert(e.name.clone(), m.clone());
            }
        } else {
            player_actors.insert(e.name.clone());
        }
    }

    // Fallback target map keyed by (av_2dp_i64, actor_name) -> ordered list of enemy targets
    // observed in OnUseSkill (mirrors scripts/rust_reconcile.py player_enemy_targets fallback).
    let mut fallback_targets_by_av_actor: FxHashMap<(i64, String), Vec<String>> =
        FxHashMap::default();
    let mut fallback_target_cursor: FxHashMap<(i64, String), usize> = FxHashMap::default();
    for su in &log.skill_uses {
        if !su.battle_started || su.actor_team != "Player" {
            continue;
        }
        if !matches!(su.skill_type.as_str(), "Normal" | "BPSkill" | "Servant" | "Skill" | "") {
            continue;
        }
        let actor_nm = match oracles.player_uid_to_name.get(&su.actor_uid) {
            Some(nm) => nm.clone(),
            None if su.actor_uid > 0 => format!("UID_{}", su.actor_uid),
            None => continue,
        };
        let mut tgt_name: Option<String> = None;
        if let Some(sel) = su.selected_target.as_ref() {
            if sel.team == "Enemy" {
                if let Some(enm) = oracles.enemy_uid_map.get(&sel.uid) {
                    tgt_name = Some(enm.clone());
                }
            }
        }
        if tgt_name.is_none() {
            for t in &su.targets {
                if t.team == "Enemy" {
                    if let Some(enm) = oracles.enemy_uid_map.get(&t.uid) {
                        tgt_name = Some(enm.clone());
                        break;
                    }
                }
            }
        }
        if let Some(enm) = tgt_name {
            let av_k = (su.av * 100.0).round() as i64;
            fallback_targets_by_av_actor
                .entry((av_k, actor_nm))
                .or_default()
                .push(enm);
        }
    }

    let mut av_budget = oracles.final_av;
    if let Some(ov) = opts.av_budget_override {
        av_budget = av_budget.min(ov);
    }

    let t_sim_start = Instant::now();
    sim.world.oracle.crit_oracle_queues = saved_crit_oracle;
    sim.world.damage_log.clear();
    sim.drain_scheduler()?;

    if let Some(ref snap_path) = opts.dump_snapshot {
        let snap_json = sim.export_kernel_snapshot_json();
        std::fs::write(snap_path, snap_json)
            .map_err(|e| format!("failed to write snapshot {}: {e}", snap_path.display()))?;
    }

    if let Some((_, av0, _, owner0, _)) = sim.peek_replay_ult(None) {
        if av0 <= 1e-4 && owner0 == "环境/插队" {
            sim.replay_fire_due_ults(false)?;
        }
    }

    let mut av_drift: Option<AvDriftInfo> = None;
    let check_av_drift = |sim: &mut TurnSimulator, av_drift: &mut Option<AvDriftInfo>| -> bool {
        let popped = sim.drain_replay_popped_turns();
        if popped.is_empty() || av_drift.is_some() {
            return av_drift.is_some();
        }
        for (p_actor, p_kind, p_turn_idx, p_gt_av, p_rs_av) in popped {
            let delta_av = p_rs_av - p_gt_av;
            if delta_av.abs() > opts.av_drift_tol {
                let span = (p_rs_av - p_gt_av).abs() + 25.0;
                let span = span.max(30.0);
                let raw = sim.world.diag.delay_diag.clone();
                let filtered: Vec<_> = raw
                    .iter()
                    .filter(|row| {
                        (row.0 - p_rs_av).abs() <= span
                            && row.1 == p_actor
                            && row.0 <= p_rs_av + 0.05
                    })
                    .cloned()
                    .collect();
                let delays = if !filtered.is_empty() {
                    filtered.into_iter().rev().take(12).rev().collect()
                } else {
                    raw.into_iter().rev().take(12).rev().collect()
                };
                *av_drift = Some(AvDriftInfo {
                    actor: p_actor,
                    kind: p_kind,
                    turn_idx: p_turn_idx,
                    gt_av: p_gt_av,
                    rs_av: p_rs_av,
                    delta_av,
                    tol: opts.av_drift_tol,
                    delays,
                });
                return true;
            }
        }
        false
    };

    let mut steps = 0usize;
    let mut idle_steps = 0usize;
    if check_av_drift(&mut sim, &mut av_drift) && opts.stop_on_av_drift {
        steps = opts.max_steps;
    }

    while steps < opts.max_steps {
        let cur_av_now = sim.world.current_av;
        let head_u = sim.peek_replay_ult(None);
        let nxt_peek = sim.peek_next_actor();
        let land_peek = sim.peek_landing_av();
        let has_pending_spirit_at_budget = nxt_peek.as_deref().is_some_and(|nm| {
            !player_actors.contains(nm)
                && !is_enemy_entity_name(&sim, &mut enemy_names, nm)
                && !countdown_names.contains(nm)
                && land_peek <= av_budget + 1e-4
        });

        let should_continue = cur_av_now <= av_budget
            || (cur_av_now <= av_budget + 1e-4
                && (sim.replay_turns_matched() < turn_total
                    || head_u.as_ref().is_some_and(|u| u.1 <= av_budget)
                    || has_pending_spirit_at_budget));
        if !should_continue {
            break;
        }
        steps += 1;

        if sim.world.current_turn_entity.is_none() {
            loop {
                let now0 = sim.world.current_av;
                let land_av = sim.peek_landing_av();
                let mut ult_av: Option<f64> = None;
                let head_u = sim.peek_replay_ult(None);
                if let Some((_, cand_ult, _, ref cand_turn_owner, _)) = head_u {
                    if now0 < cand_ult && cand_ult <= land_av && cand_ult <= av_budget + 1e-4 {
                        let nxt = sim.peek_next_actor();
                        let blocked_enemy = cand_ult >= land_av - 0.25
                            && nxt.as_deref().is_some_and(|nm| {
                                is_enemy_entity_name(&sim, &mut enemy_names, nm)
                                    || countdown_names.contains(nm)
                                    || battle_event_names.contains(nm)
                                    || nm.starts_with("BattleEvent_")
                            });
                        let blocked_player_owner = cand_ult >= land_av - 0.25
                            && nxt.as_deref().is_some_and(|nm| {
                                !is_enemy_entity_name(&sim, &mut enemy_names, nm)
                                    && !countdown_names.contains(nm)
                                    && !battle_event_names.contains(nm)
                                    && !nm.starts_with("BattleEvent_")
                                    && cand_turn_owner == nm
                            });
                        let is_blocked_at_cand = sim
                            .peek_replay_ult(Some(cand_ult))
                            .is_some_and(|u| u.4);
                        if !blocked_enemy
                            && !blocked_player_owner
                            && !(cand_ult >= land_av - 0.25 && is_blocked_at_cand)
                        {
                            ult_av = Some(cand_ult);
                        }
                    }
                }
                let aha_av = sim
                    .peek_next_aha_av(now0, land_av)
                    .filter(|&a| a <= av_budget + 1e-4);
                if ult_av.is_none() && aha_av.is_none() {
                    break;
                }
                if let Some(a_av) = aha_av {
                    if ult_av.is_none_or(|u_av| a_av <= u_av + 1e-6) {
                        sim.advance_clock(a_av - now0);
                        sim.fire_due_aha_turns()?;
                        sim.replay_fire_due_ults(false)?;
                        continue;
                    }
                }
                if let Some(u_av) = ult_av {
                    sim.advance_clock(u_av - now0);
                    sim.fire_due_aha_turns()?;
                    sim.replay_fire_due_ults(false)?;
                }
            }
        }

        let nxt = sim.peek_next_actor();
        let now_b = sim.world.current_av;
        let head_u = sim.peek_replay_ult(None);
        let skip_fire_before_advance = head_u.as_ref().is_some_and(|u| {
            (u.1 - now_b).abs() < 0.25
                && u.3 != "环境/插队"
                && nxt.as_deref().is_some_and(|nm| {
                    is_enemy_entity_name(&sim, &mut enemy_names, nm)
                        || countdown_names.contains(nm)
                        || (!battle_event_names.contains(nm)
                            && !nm.starts_with("BattleEvent_")
                            && u.3 == nm)
                })
        });
        if !skip_fire_before_advance {
            sim.replay_fire_due_ults(false)?;
        }

        if sim.world.current_turn_entity.is_none() && sim.peek_landing_av() > av_budget + 1e-4 {
            break;
        }

        let Some(actor_name) = sim.advance_to_next_turn()? else {
            idle_steps += 1;
            if idle_steps > 50 {
                break;
            }
            continue;
        };
        idle_steps = 0;

        let head_u = sim.peek_replay_ult(None);
        let is_enemy_actor = is_enemy_entity_name(&sim, &mut enemy_names, &actor_name);
        let pre_turn_ult = sim.should_fire_pre_turn_ults(&actor_name)
            || sim.world.current_av < 1e-4
            || (!is_enemy_actor && head_u.as_ref().is_some_and(|u| u.3 == actor_name));
        if pre_turn_ult {
            sim.replay_fire_due_ults(false)?;
            if sim.world.current_turn_entity.is_none() {
                continue;
            }
        }

        let mut act_kind: Option<ActionKind> = None;
        let mut skip_turn = false;
        let mut target_ids: Option<Vec<String>> = None;
        if !is_enemy_actor && !countdown_names.contains(&actor_name) {
            let dec = sim.pop_replay_actor_decision(&actor_name, false);
            if check_av_drift(&mut sim, &mut av_drift) && opts.stop_on_av_drift {
                break;
            }
            if let Some((ov, tgts)) = dec {
                act_kind = Some(ov);
                target_ids = tgts;
            } else if player_actors.contains(&actor_name) {
                if sim.world.current_av >= av_budget - 1e-4
                    && sim.replay_turns_matched() >= turn_total
                {
                    break;
                }
                skip_turn = true;
            }
            if target_ids.is_none() && !skip_turn && !fallback_targets_by_av_actor.is_empty() {
                let lookup_actor = servant_to_master
                    .get(&actor_name)
                    .map(String::as_str)
                    .unwrap_or(actor_name.as_str());
                let cur_k = (sim.world.current_av * 100.0).round() as i64;
                let mut matched_key: Option<(i64, String)> = None;
                for delta in [0i64, -1, 1, -2, 2, -3, 3, -4, 4, -5, 5] {
                    let cand = (cur_k + delta, lookup_actor.to_string());
                    if fallback_targets_by_av_actor
                        .get(&cand)
                        .is_some_and(|v| !v.is_empty())
                    {
                        matched_key = Some(cand);
                        break;
                    }
                }
                if let Some(mk) = matched_key {
                    if let Some(enames) = fallback_targets_by_av_actor.get(&mk) {
                        let cur_idx = fallback_target_cursor.get(&mk).copied().unwrap_or(0);
                        fallback_target_cursor.insert(mk, cur_idx + 1);
                        let pick = &enames[cur_idx.min(enames.len() - 1)];
                        target_ids = Some(vec![pick.clone()]);
                    }
                }
            }
        }

        if opts.show_timeline
            && opts
                .inspect_av
                .is_none_or(|iav| (sim.world.current_av - iav).abs() <= opts.av_window)
        {
            println!(
                "  [RS_TURN] av={:7.4} actor={} ov={:?} skip={} tgts={:?}",
                sim.world.current_av, actor_name, act_kind, skip_turn, target_ids
            );
        }

        if skip_turn {
            if let Some(cur) = sim.world.current_turn_entity.clone() {
                if let Some(e) = sim.world.get_entity_mut(&cur) {
                    e.skip_current_turn = true;
                }
            }
        }
        sim.execute_current_turn(act_kind, target_ids)?;
        sim.fire_due_aha_turns()?;
        sim.replay_fire_due_ults(false)?;
        if check_av_drift(&mut sim, &mut av_drift) && opts.stop_on_av_drift {
            break;
        }
    }

    if !(opts.stop_on_av_drift && av_drift.is_some()) {
        sim.replay_drain_remaining_ults(av_budget)?;
    }

    let sim_ms = t_sim_start.elapsed().as_secs_f64() * 1000.0;
    let ults_matched = sim.replay_ults_matched();
    let turns_matched = sim.replay_turns_matched();

    // Update enemy_names with any late-spawned enemies.
    for e in &sim.world.entities {
        if e.is_enemy {
            enemy_names.insert(e.name.clone());
        }
    }

    // Aggregate GT non-DoT damage (with optional av_budget_override filter).
    let mut gt_by_av: BTreeMap<i64, f64> = BTreeMap::new();
    let mut gt_total = 0.0_f64;
    for d in &log.damages {
        if !d.battle_started {
            continue;
        }
        if opts.av_budget_override.is_some() && d.av > av_budget + 1e-4 {
            continue;
        }
        if d.attacker_team != "Player"
            || matches!(d.attacker_entity_type.as_str(), "BattleEvent" | "LevelEntity")
            || d.dmg_type == "DoT"
        {
            continue;
        }
        let av_k = (d.av * 100.0).round() as i64;
        *gt_by_av.entry(av_k).or_insert(0.0) += d.damage;
        gt_total += d.damage;
    }

    if opts.show_timeline && opts.inspect_av.is_some() {
        for row in &sim.world.diag.delay_diag {
            if opts.inspect_av.is_none_or(|iav| (row.0 - iav).abs() <= opts.av_window) {
                println!(
                    "  [DELAY] av={:7.4} ent={} old={:.1} new={:.1} tag={} cur={} rq={:?}",
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6
                );
            }
        }
    }

    // Aggregate Rust non-DoT player-side damage.
    let mut rs_by_av: BTreeMap<i64, f64> = BTreeMap::new();
    let mut sim_total = 0.0_f64;
    for rec in &sim.world.damage_log {
        if opts.av_budget_override.is_some() && rec.av > av_budget + 1e-4 {
            continue;
        }
        if enemy_names.contains(&rec.attacker_id)
            || countdown_names.contains(&rec.attacker_id)
            || battle_event_names.contains(&rec.attacker_id)
            || rec.attacker_id.starts_with("BattleEvent_")
        {
            continue;
        }
        if rec.is_dot || rec.skill_type == "DoT" {
            continue;
        }
        let av_k = (rec.av * 100.0).round() as i64;
        *rs_by_av.entry(av_k).or_insert(0.0) += rec.breakdown.final_damage;
        sim_total += rec.breakdown.final_damage;
    }

    let total_err = if gt_total > 0.0 {
        (sim_total - gt_total).abs() / gt_total
    } else {
        0.0
    };

    let mut all_av_keys: Vec<i64> = gt_by_av.keys().chain(rs_by_av.keys()).copied().collect();
    all_av_keys.sort_unstable();
    all_av_keys.dedup();

    let mut max_turn_err = 0.0f64;
    let mut diff_rows = Vec::new();
    let mut first_diff: Option<TurnDiff> = None;
    for av_k in all_av_keys {
        let gd = gt_by_av.get(&av_k).copied().unwrap_or(0.0);
        let sd = rs_by_av.get(&av_k).copied().unwrap_or(0.0);
        let err = if gd > 0.0 {
            (sd - gd).abs() / gd
        } else if sd > 0.0 {
            1.0
        } else {
            0.0
        };
        max_turn_err = max_turn_err.max(err);
        let av_f = av_k as f64 / 100.0;
        if err > 1e-6 && first_diff.is_none() {
            first_diff = Some(TurnDiff {
                av: av_f,
                gt_damage: gd,
                sim_damage: sd,
                rel_err: err,
            });
        }
        if err > 1e-6 || opts.verbose {
            diff_rows.push((av_f, gd, sd, err));
        }
    }

    let unhandled_tasks = sorted_unhandled_tasks(&sim.world.unhandled_task_counts);
    let report = ReconcileReport {
        log_name: log_name.clone(),
        total_err,
        max_turn_err,
        turns_matched,
        turns_total: turn_total,
        ults_matched,
        ults_total,
        forced_or_failed: 0,
        sp_granted: 0.0,
        ult_energy_granted: 0.0,
        memoria_granted: 0.0,
        enemy_hit_mismatches: 0,
        unhandled_tasks,
        first_diff,
    };
    let triage = classify_report(&report, 1e-6);

    let mut inspect = InspectData::default();
    if let Some(iav) = opts.inspect_av {
        inspect.rs_hits = filter_damage_diag_by_av(&sim.world.damage_log, iav, opts.av_window);
        for d in &log.damages {
            if d.battle_started
                && (d.av - iav).abs() <= opts.av_window
                && d.attacker_team == "Player"
                && !matches!(d.attacker_entity_type.as_str(), "BattleEvent" | "LevelEntity")
                && d.dmg_type != "DoT"
            {
                let actor_nm = oracles
                    .player_uid_to_name
                    .get(&d.attacker_uid)
                    .cloned()
                    .unwrap_or_else(|| format!("UID_{}", d.attacker_uid));
                let tgt_nm = oracles
                    .enemy_uid_map
                    .get(&d.target_uid)
                    .cloned()
                    .unwrap_or_else(|| d.target_name.clone());
                inspect.gt_hits.push((
                    d.av,
                    actor_nm,
                    tgt_nm,
                    d.ability_name.clone(),
                    d.is_crit,
                    d.damage,
                ));
            }
        }
        inspect.delays = sim
            .world
            .diag
            .delay_diag
            .iter()
            .filter(|row| (row.0 - iav).abs() <= opts.av_window)
            .cloned()
            .collect();
        inspect.debuffs = sim
            .world
            .diag
            .debuff_stack_diag
            .iter()
            .filter(|row| (row.0 - iav).abs() <= opts.av_window)
            .cloned()
            .collect();
    }

    Ok(ReconcileOutcome {
        log_name,
        stage_id: log.meta.stage_id,
        gt_total,
        sim_total,
        av_budget,
        rs_final_av: sim.world.current_av,
        sim_ms,
        total_s: t0.elapsed().as_secs_f64(),
        diff_rows,
        av_drift,
        report,
        triage,
        inspect,
    })
}

/// Convenience wrapper for single-case runs that loads `AbilityIndex` (with `HSRABI01` cache)
/// and runs `reconcile_case_with_loader`.
pub fn reconcile_case(
    data_root: &Path,
    log_path: &Path,
    opts: &ReconcileOptions,
) -> Result<ReconcileOutcome, String> {
    let mut loader = GameDataLoader::new(data_root);
    reconcile_case_with_loader(&mut loader, log_path, opts)
}

