//! Pure Rust Honkai: Star Rail battle simulator micro-kernel and ConfigAbility VM.
//!
//! Phase 1 modules:
//! - [`expr`]: `.NET` 32-bit string hash & `PostfixExpr` stack bytecode evaluator
//! - [`priority_table`]: Official `PriorityConfig.json` total-order priority axis & enums
//! - [`sp`]: Skill Point (SP) pool manager
//! - [`damage`]: Pure 8-multiplier damage calculation pipeline
//! - [`entity`]: Combat entity state & AV runway arithmetic
//! - [`status`]: Single-ledger dynamic stat & parent-linked status manager
//! - [`scheduler`]: 4-tier extra-action / follow-up / extra-turn scheduler with 3 stage fences

pub mod audit;
pub mod builder;
pub mod damage;
pub mod diag;
pub mod entity;
pub mod expr;
pub mod priority_table;
pub mod replay;
pub mod scheduler;
pub mod simulator;
pub mod snapshot;
pub mod sp;
pub mod stage;
pub mod status;
pub mod vm;
