//! Rust VM execution engine (Phase 2).
//!
//! - `ir`: Zero-allocation pre-compiled IR for `ConfigAbility` & `Modifiers`
//! - `modifier_engine`: Official Modifier host, stacking, stat-sum cache, and priority event dispatcher
//! - `target_alias`: Official `TargetAlias` / `TargetType` compound expression evaluator
//! - `predicates`: Official `ConfigAbility` Predicate evaluator
//! - `executor`: Integrated `BattleWorld` & `ConfigAbility` TaskExecutor

pub mod executor;
pub mod ir;
pub mod modifier_engine;
pub mod predicates;
pub mod target_alias;
