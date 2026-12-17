//! Registry of all 12 suites / 33 V2 golden battle logs.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct GoldenCase {
    pub suite: &'static str,
    pub stage_id: i64,
    pub log_file: &'static str,
    pub turn_limit: f64,
    pub total_limit: Option<f64>,
    pub dot_limit: Option<f64>,
    pub require_dot_diffs: bool,
    pub check_ult_energy: bool,
}

impl GoldenCase {
    pub fn log_tag(&self) -> &str {
        let stem = self
            .log_file
            .strip_suffix(".jsonl")
            .unwrap_or(self.log_file);
        stem.strip_prefix("battle_").unwrap_or(stem)
    }

    pub fn key(&self) -> String {
        format!("{}/{}", self.stage_id, self.log_tag())
    }
}

const fn case_default(suite: &'static str, stage_id: i64, log_file: &'static str) -> GoldenCase {
    GoldenCase {
        suite,
        stage_id,
        log_file,
        turn_limit: 1e-6,
        total_limit: Some(1e-6),
        dot_limit: None,
        require_dot_diffs: false,
        check_ult_energy: true,
    }
}

const fn case_no_total(suite: &'static str, stage_id: i64, log_file: &'static str) -> GoldenCase {
    GoldenCase {
        suite,
        stage_id,
        log_file,
        turn_limit: 1e-6,
        total_limit: None,
        dot_limit: None,
        require_dot_diffs: false,
        check_ult_energy: true,
    }
}

const fn case_dot(
    suite: &'static str,
    stage_id: i64,
    log_file: &'static str,
    require_dot_diffs: bool,
) -> GoldenCase {
    GoldenCase {
        suite,
        stage_id,
        log_file,
        turn_limit: 1e-6,
        total_limit: Some(1e-6),
        dot_limit: Some(1e-6),
        require_dot_diffs,
        check_ult_energy: true,
    }
}

pub const GOLDEN_CASES: &[GoldenCase] = &[
    // 1. 1052096
    case_dot("1052096", 1052096, "battle_20261126_060855.jsonl", true),
    // 2. 1052106
    case_dot("1052106", 1052106, "battle_20261203_014306.jsonl", true),
    // 3. 30126121
    case_no_total("30126121", 30126121, "battle_20261122_023506.jsonl"),
    // 4. 30126122
    case_no_total("30126122", 30126122, "battle_20261114_155925.jsonl"),
    case_no_total("30126122", 30126122, "battle_20261115_041608.jsonl"),
    // 5. 30126123
    case_no_total("30126123", 30126123, "battle_20261122_023749.jsonl"),
    case_no_total("30126123", 30126123, "battle_20261122_193501.jsonl"),
    // 6. 30325041_43
    case_no_total("30325041_43", 30325041, "battle_20261122_232910.jsonl"),
    case_no_total("30325041_43", 30325042, "battle_20261122_233304.jsonl"),
    case_no_total("30325041_43", 30325043, "battle_20261122_233727.jsonl"),
    // 7. 30326041_43
    case_default("30326041_43", 30326041, "battle_20261130_060208.jsonl"),
    case_default("30326041_43", 30326042, "battle_20261203_030952.jsonl"),
    case_default("30326041_43", 30326043, "battle_20261203_031656.jsonl"),
    case_default("30326041_43", 30326043, "battle_20261211_140857.jsonl"),
    // 8. 30510021
    case_default("30510021", 30510021, "battle_20261025_131019.jsonl"),
    case_default("30510021", 30510021, "battle_20261026_062503.jsonl"),
    case_default("30510021", 30510021, "battle_20261101_171232.jsonl"),
    case_default("30510021", 30510021, "battle_20261027_012050.jsonl"),
    // 9. 30511012
    case_dot("30511012", 30511012, "battle_20261128_033442.jsonl", false),
    case_dot("30511012", 30511012, "battle_20261207_044913.jsonl", true),
    case_dot("30511012", 30511012, "battle_20261207_045350.jsonl", false),
    case_dot("30511012", 30511012, "battle_20261207_045951.jsonl", false),
    // 10. 30511021
    case_default("30511021", 30511021, "battle_20261128_031017.jsonl"),
    case_default("30511021", 30511021, "battle_20261128_032529.jsonl"),
    // 11. 420564_84
    case_default("420564_84", 420564, "battle_20261124_085116.jsonl"),
    case_default("420564_84", 420574, "battle_20261124_085908.jsonl"),
    case_default("420564_84", 420584, "battle_20261124_090259.jsonl"),
    // 12. 30127101 / 30127102 / 30127111 / 30127121 / 30127122 / 30127123 (MoC 4.7)
    case_default("30127101", 30127101, "battle_20261216_234105.jsonl"),
    case_default("30127121", 30127121, "battle_20261216_234824.jsonl"),
    case_default("30127122", 30127122, "battle_20261216_235051.jsonl"),
    case_default("30127102", 30127102, "battle_20261216_234205.jsonl"),
    case_default("30127111", 30127111, "battle_20261216_234336.jsonl"),
    case_default("30127123", 30127123, "battle_20261217_051552.jsonl"),
];

/// Find a `GoldenCase` by exact filename, stem/tag, `stage_id/tag`, or unique substring.
pub fn find_golden_case(query: &str) -> Option<&'static GoldenCase> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    GOLDEN_CASES
        .iter()
        .find(|c| {
            c.log_file == q
                || c.log_tag() == q
                || c.key() == q
                || format!("{q}.jsonl") == c.log_file
                || format!("battle_{q}.jsonl") == c.log_file
        })
        .or_else(|| {
            GOLDEN_CASES
                .iter()
                .find(|c| c.log_file.contains(q) || c.key().contains(q))
        })
}

/// Resolve a `GoldenCase` log path relative to `<repo_root>/battle_logs/`.
pub fn resolve_case_path(repo_root: &Path, case: &GoldenCase) -> PathBuf {
    repo_root.join("battle_logs").join(case.log_file)
}
