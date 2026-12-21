//! Remembrance / Memosprite / Team-Energy-Activation archetype solver profile.
//!
//! Stub implementation for Phase 2 core refactor; Phase 3 Remembrance specialist will flesh out
//! memosprite-lifecycle anchors, frontier dedup against same-AV `NextTurn` clone flooding,
//! and team-energy-activation ult timing.

use crate::solver::archetype::{ArchetypeKind, ArchetypeProfile};

pub struct RemembranceProfile;

impl ArchetypeProfile for RemembranceProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Remembrance
    }
}
