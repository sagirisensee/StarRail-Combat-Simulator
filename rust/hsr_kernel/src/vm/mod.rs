//! Rust VM execution engine (Phase 2).
//!
//! - `ir`: Zero-allocation pre-compiled IR for `ConfigAbility` & `Modifiers`
//! - `modifier_engine`: Official Modifier host, stacking, stat-sum cache, and priority event dispatcher

pub mod ir;
pub mod modifier_engine;
