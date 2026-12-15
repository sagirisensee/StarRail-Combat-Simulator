//! Pure Rust V2 battle-log reconciliation (M3).
//!
//! Provides zero-Python parsing of Veritas `schema_version == 2` JSONL logs,
//! automatic mechanical RNG truth extraction (`oracle`), 5-way divergence
//! triage (`triage`), golden case registry (`golden_cases`), and direct
//! `TurnSimulator` reconciliation (`reconciler`).

pub mod golden_cases;
pub mod oracle;
pub mod reconciler;
pub mod triage;
pub mod v2_log;

pub use golden_cases::{find_golden_case, resolve_case_path, GoldenCase, GOLDEN_CASES};
pub use oracle::{extract_full_oracles, AutoRngOracle, FullV2Oracles};
pub use reconciler::{
    build_freerun_spec_from_v2_log, reconcile_case, reconcile_case_with_loader, AvDriftInfo,
    InspectData, ReconcileOptions, ReconcileOutcome,
};
pub use triage::{classify_report, ReconcileReport, TriageCategory, TriageResult, TurnDiff};
pub use v2_log::{
    parse_v2_log, BattleMeta, DamageEvent, EnemySpawn, PreBattleAvatar, SkillUseEvent, TargetRef,
    TurnEvent, V2BattleLog,
};
