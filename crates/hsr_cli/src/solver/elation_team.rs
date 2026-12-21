//! Elation / Aha (`StartElationTime`) / Punchline archetype solver profile.
//!
//! Stub implementation for Phase 2 core refactor; Phase 3 Elation specialist will flesh out
//! post-Aha-extra ult delays, overflow-threshold holds, and `FriendSelect` multi-ult pairing.

use crate::solver::archetype::{ArchetypeKind, ArchetypeProfile};

pub struct ElationProfile;

impl ArchetypeProfile for ElationProfile {
    fn kind(&self) -> ArchetypeKind {
        ArchetypeKind::Elation
    }
}
