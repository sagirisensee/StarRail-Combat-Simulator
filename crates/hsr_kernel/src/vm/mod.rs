//! Rust VM execution engine (Phase 2).
//!
//! - `ir`: Zero-allocation pre-compiled IR for `ConfigAbility` & `Modifiers`
//! - `modifier_engine`: Official Modifier host, stacking, stat-sum cache, and priority event dispatcher
//! - `target_alias`: Official `TargetAlias` / `TargetType` compound expression evaluator
//! - `predicates`: Official `ConfigAbility` Predicate evaluator
//! - `executor`: Core `BattleWorld` & `ConfigAbility` TaskExecutor dispatcher
//! - `death`: Dying / deathrattle / limbo finalization pipeline
//! - `replay_oracle`: V2 replay oracle lookup helpers
//! - `world_traits`: `TargetWorld` & `PredicateWorld` trait implementations
//! - `ops`: Categorized ConfigAbility task operator implementations (`combat`, `dynamic`, `modifier`, `stage`, `turn`)

pub mod coverage;
pub mod death;
pub mod executor;
pub mod ir;
pub mod modifier_engine;
pub mod ops;
pub mod predicates;
pub mod prunable;
pub mod replay_oracle;
pub mod target_alias;
pub mod world;
pub mod world_traits;
