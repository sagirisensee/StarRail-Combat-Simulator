//! Registry of all 11 suites / 27 V2 golden battle logs (1-to-1 with `simulator/vm/reconcile/golden_cases.py`).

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

pub const GOLDEN_CASES: &[GoldenCase] = &[];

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
