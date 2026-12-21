//! Modular Auto-Axis Solver facade (`crates/hsr_cli/src/solver/`).
//!
//! Exposes the core solver types (`BeamConfig`, `HoldRule`, `UltDecision`, `ActionFlip`,
//! `SolverPriors`, `replay_ult_decisions_and_finish`), the data/mechanics-driven
//! `ArchetypeProfile` / `TeamSignals` / `CompositeProfile` framework, and the 4 archetype
//! specialist modules (`break_team`, `elation_team`, `remembrance_team`, `dot_team`).

pub mod archetype;
pub mod break_team;
pub mod dot_team;
pub mod elation_team;
pub mod remembrance_team;

#[allow(unused_imports)]
pub use archetype::{
    detect_profiles, detect_profiles_with_priors, ArchetypeKind, ArchetypeProfile, BeamNodeView,
    CompositeProfile, FrontierKey, TeamSignals,
};
#[allow(unused_imports)]
pub use crate::beam::{
    apply_enemy_target_sweep, beam_search_ult_timing, beam_search_ult_timing_with_progress,
    refine_ally_targets, refine_per_action_ea, refine_per_action_ea_with_flips,
    refine_two_move_lookahead, refine_ult_delays, replay_ult_decisions_and_finish,
    sweep_enemy_target_policy, sweep_joint_ally_targets, upper_bound_av_cutoff, ActionFlip,
    AllyTargetChange, AllyTargetRefineResult, BeamConfig, BeamSearchResult, EnemyTargetSweepResult,
    HoldRule, JointTargetSweepResult, PerActionRefineResult, SolverPriors, UltChoice, UltDecision,
    UltDelayRefineResult,
};
#[allow(unused_imports)]
pub use crate::freerun::RolloutMetrics;
