//! Structured per-hit multiplier diagnostics & unhandled-task reporting.
//!
//! Provides zero-Python diagnostic views over [`crate::vm::executor::DamageEventRecord`]
//! and `BattleWorld::unhandled_task_counts` so reconciliation runners and future `hsr_cli`
//! commands can pinpoint multiplier ratios (`R = GT / RS`) and missing opcodes in seconds.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::vm::executor::DamageEventRecord;

/// Flattened per-hit multiplier breakdown for diagnostic inspection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DamageDiagRecord {
    pub av: f64,
    pub actor: String,
    pub target: String,
    pub ability: String,
    pub element: String,
    pub skill_type: String,
    pub attack_type: String,
    pub base: f64,
    pub dmg_boost: f64,
    pub def_mult: f64,
    pub res_mult: f64,
    pub vuln_mult: f64,
    /// Combined independent damage reduction (`barrier_mult * fatigue_mult`).
    pub dmg_red: f64,
    /// Toughness broken/unbroken multiplier (`1.0` if broken/ally, `1 - toughness_dmg_reduction` otherwise).
    pub broken: f64,
    pub crit: f64,
    pub is_crit: bool,
    pub is_dot: bool,
    pub toughness_damage: f64,
    pub final_dmg: f64,
    pub raw_dmg_boost: f64,
    pub def_shred: f64,
    pub eff_res: f64,
    pub elation_point_num: f64,
    pub punchline_mult: f64,
}

impl DamageDiagRecord {
    pub fn from_event(rec: &DamageEventRecord) -> Self {
        let b = &rec.breakdown;
        Self {
            av: rec.av,
            actor: rec.attacker_id.clone(),
            target: rec.target_id.clone(),
            ability: rec.ability_name.clone(),
            element: rec.element.clone(),
            skill_type: rec.skill_type.clone(),
            attack_type: rec.attack_type.clone(),
            base: b.base_dmg,
            dmg_boost: b.dmg_boost_mult,
            def_mult: b.def_mult,
            res_mult: b.res_mult,
            vuln_mult: b.vuln_mult,
            dmg_red: b.barrier_mult * b.fatigue_mult,
            broken: b.reduction_mult,
            crit: b.crit_mult,
            is_crit: b.is_crit,
            is_dot: rec.is_dot,
            toughness_damage: rec.toughness_damage,
            final_dmg: b.final_damage,
            raw_dmg_boost: b.dmg_boost,
            def_shred: b.def_shred,
            eff_res: b.eff_res,
            elation_point_num: b.elation_point_num,
            punchline_mult: b.punchline_mult,
        }
    }
}

/// Convert all damage log events into structured diagnostic records.
pub fn collect_damage_diag(records: &[DamageEventRecord]) -> Vec<DamageDiagRecord> {
    records.iter().map(DamageDiagRecord::from_event).collect()
}

/// Filter damage log events within `|rec.av - target_av| <= tol`.
pub fn filter_damage_diag_by_av(
    records: &[DamageEventRecord],
    target_av: f64,
    tol: f64,
) -> Vec<DamageDiagRecord> {
    let tol = tol.max(0.0);
    records
        .iter()
        .filter(|r| (r.av - target_av).abs() <= tol)
        .map(DamageDiagRecord::from_event)
        .collect()
}

/// Return unhandled task counts sorted descending by count, then ascending by task name.
pub fn sorted_unhandled_tasks(counts: &BTreeMap<String, usize>) -> Vec<(String, usize)> {
    let mut items: Vec<(String, usize)> = counts
        .iter()
        .filter(|(_, &c)| c > 0)
        .map(|(k, &c)| (k.clone(), c))
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items
}

/// Diagnostic trace buffers for `BattleWorld` (all guarded by `trace_enabled` for zero-cost normal runs).
#[derive(Debug, Clone, Default)]
pub struct BattleDiagState {
    pub trace_enabled: bool,
    pub infinite_spawn_diag: Vec<(f64, String, usize, Vec<i32>)>,
    pub defer_kill_diag: Vec<(f64, String, String, bool, bool, String)>,
    pub debuff_stack_diag: Vec<(f64, String, String, String)>,
    pub delay_diag: Vec<(f64, String, f64, f64, String, String, Vec<String>)>,
}
