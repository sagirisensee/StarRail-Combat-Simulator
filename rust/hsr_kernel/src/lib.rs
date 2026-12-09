//! Pure Rust Honkai: Star Rail battle simulator micro-kernel and ConfigAbility VM.
//!
//! Phase 1 modules:
//! - [`expr`]: `.NET` 32-bit string hash & `PostfixExpr` stack bytecode evaluator
//! - [`priority_table`]: Official `PriorityConfig.json` total-order priority axis & enums
//! - [`sp`]: Skill Point (SP) pool manager
//! - [`damage`]: Pure 8-multiplier damage calculation pipeline

pub mod damage;
pub mod expr;
pub mod priority_table;
pub mod sp;
