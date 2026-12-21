//! DoT / Detonation archetype solver profile.
//!
//! Stub implementation for Phase 2 core refactor; Phase 3 DoT specialist will flesh out
//! apply-before-detonate same-AV ordering, pre-enemy-turn detonation holds, and SP-priority
//! seed biases.

use crate::solver::archetype::{ArchetypeKind, ArchetypeProfile};

pub struct DotProfile;

impl ArchetypeProfile for DotProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Dot
    }
}
