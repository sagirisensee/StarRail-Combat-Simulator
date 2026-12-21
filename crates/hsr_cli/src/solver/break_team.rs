//! Break / SuperBreak / Exo-Toughness archetype solver profile.
//!
//! Stub implementation for Phase 2 core refactor; Phase 3 Break specialist will flesh out
//! break-timing anchors, staggered team-advance (DDD) holds, and AoE/BE ally targeting.

use crate::solver::archetype::{ArchetypeKind, ArchetypeProfile};

pub struct BreakProfile;

impl ArchetypeProfile for BreakProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Break
    }
}
