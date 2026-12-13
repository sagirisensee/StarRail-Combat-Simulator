//! Pure Rust V2 battle-log reconciliation foundation (M3).
//!
//! Provides zero-Python parsing of Veritas `schema_version == 2` JSONL logs,
//! automatic mechanical RNG truth extraction (`AutoRngOracle`), and 5-way
//! divergence triage (`TriageCategory`).

pub mod oracle;
pub mod triage;
pub mod v2_log;

pub use oracle::AutoRngOracle;
pub use triage::{classify_report, ReconcileReport, TriageCategory, TriageResult, TurnDiff};
pub use v2_log::{
    parse_v2_log, BattleMeta, DamageEvent, EnemySpawn, PreBattleAvatar, SkillUseEvent, TurnEvent,
    V2BattleLog,
};
