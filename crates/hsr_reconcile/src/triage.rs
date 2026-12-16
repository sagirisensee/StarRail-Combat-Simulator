//! Pure-Rust 5-way divergence triage classifier (matching `scripts/new_log_triage.py`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriageCategory {
    Aligned,
    UnimplementedNode,
    TimingOrHitMismatch,
    MissingRngTruth,
    MultiplierDeviation,
    GrantLeakage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnDiff {
    pub av: f64,
    pub gt_damage: f64,
    pub sim_damage: f64,
    pub rel_err: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub log_name: String,
    pub total_err: f64,
    pub max_turn_err: f64,
    pub turns_matched: usize,
    pub turns_total: usize,
    pub ults_matched: usize,
    pub ults_total: usize,
    pub forced_or_failed: usize,
    pub sp_granted: f64,
    pub ult_energy_granted: f64,
    pub memoria_granted: f64,
    pub enemy_hit_mismatches: usize,
    pub unhandled_tasks: Vec<(String, usize)>,
    pub first_diff: Option<TurnDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriageResult {
    pub category: TriageCategory,
    pub ratio_gt_over_sim: Option<f64>,
    pub hint: String,
}

/// Classify a `ReconcileReport` into one of the 5 actionable triage buckets (or `Aligned`).
pub fn classify_report(report: &ReconcileReport, err_threshold: f64) -> TriageResult {
    if !report.unhandled_tasks.is_empty() {
        let top = &report.unhandled_tasks[0];
        return TriageResult {
            category: TriageCategory::UnimplementedNode,
            ratio_gt_over_sim: None,
            hint: format!(
                "Unhandled VM node `{}` ({} hits); inspect official JSON and prune or implement",
                top.0, top.1
            ),
        };
    }

    let aligned = report.total_err < err_threshold
        && report.max_turn_err < err_threshold
        && report.turns_matched == report.turns_total
        && report.ults_matched == report.ults_total
        && report.forced_or_failed == 0
        && report.enemy_hit_mismatches == 0
        && report.sp_granted.abs() < 1e-6
        && report.ult_energy_granted.abs() < 1e-6
        && report.memoria_granted.abs() < 1e-6;

    if aligned {
        return TriageResult {
            category: TriageCategory::Aligned,
            ratio_gt_over_sim: Some(1.0),
            hint: "All hard alignment gates passed (<0.0001%)".to_string(),
        };
    }

    if report.enemy_hit_mismatches > 0
        || report.turns_matched != report.turns_total
        || report.ults_matched != report.ults_total
    {
        return TriageResult {
            category: TriageCategory::TimingOrHitMismatch,
            ratio_gt_over_sim: report
                .first_diff
                .as_ref()
                .filter(|d| d.sim_damage > 1e-6)
                .map(|d| d.gt_damage / d.sim_damage),
            hint: format!(
                "turns={}/{}, ults={}/{}, enemy_hit_mismatches={}",
                report.turns_matched,
                report.turns_total,
                report.ults_matched,
                report.ults_total,
                report.enemy_hit_mismatches
            ),
        };
    }

    if report.forced_or_failed > 0 {
        return TriageResult {
            category: TriageCategory::MissingRngTruth,
            ratio_gt_over_sim: None,
            hint: format!(
                "forced_or_failed={} — check AutoRngOracle coverage",
                report.forced_or_failed
            ),
        };
    }

    if report.sp_granted.abs() >= 1e-6
        || report.ult_energy_granted.abs() >= 1e-6
        || report.memoria_granted.abs() >= 1e-6
    {
        return TriageResult {
            category: TriageCategory::GrantLeakage,
            ratio_gt_over_sim: None,
            hint: format!(
                "Grant leakage: sp={:.2}, ult_e={:.2}, memoria={:.2}",
                report.sp_granted, report.ult_energy_granted, report.memoria_granted
            ),
        };
    }

    let ratio = report
        .first_diff
        .as_ref()
        .filter(|d| d.sim_damage > 1e-6)
        .map(|d| d.gt_damage / d.sim_damage);

    let sig = match ratio {
        Some(r) if (r - 0.9).abs() < 0.005 || (r - 1.0 / 0.9).abs() < 0.005 => {
            "Toughness broken multiplier (0.9 vs 1.0)"
        }
        Some(r) if (r - 0.8).abs() < 0.005 || (r - 1.25).abs() < 0.005 => {
            "20% RES or 20% damage reduction layer"
        }
        Some(_) => "Inspect per-multiplier breakdown at first divergent AV",
        None => "Zero simulated damage at first divergent AV",
    };

    TriageResult {
        category: TriageCategory::MultiplierDeviation,
        ratio_gt_over_sim: ratio,
        hint: sig.to_string(),
    }
}
