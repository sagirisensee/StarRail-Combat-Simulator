//! Official `PriorityConfig.json` total-order priority axis and action/damage enums.
//!
//! 1-to-1 parity with `simulator/priority_table.py` and `simulator/actions.py`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::BuildHasher;

pub const FOLLOW_UP_PRIORITY_BAND_START: i32 = 95;
pub const MONSTER_INSERT_ABILITY_MAX_RANK: i32 = 247;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ActionKind {
    Basic = 1,
    Skill = 2,
    Ultimate = 3,
    Technique = 4,
    Talent = 5,
    FollowUp = 6,
    MemospriteSkill = 7,
    ElationSkill = 8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum FollowUpPhase {
    Fast = 10,
    Normal = 20,
    Slow = 30,
    Counter = 40,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u16)]
pub enum ActionScheduleCategory {
    ImmediateExtraTurn = 50,
    FollowUp = 100,
    Ultimate = 150,
    AutoSkill = 200,
    ElationSkill = 300,
    ReservedExtraTurn = 350,
    VoyageExtraTurn = 400,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum DamageType {
    Basic = 0,
    Skill = 1,
    Ultimate = 2,
    Additional = 3,
    FollowUp = 4,
    Servant = 5,
    True = 6,
    Break = 7,
    DoT = 8,
    Technique = 9,
    Elation = 10,
    Direct = 11,
}

impl DamageType {
    pub fn from_tag(tag: &str) -> Self {
        match tag {
            "BasicAttack" | "Basic" | "Basic_Extra" | "EnhancedBasic" | "EnhancedBasicAttack"
            | "EnhancedBasic_Blast" => Self::Basic,
            "Skill" | "Skill_Blast" | "Memory" | "Windburst" | "Butterfly" | "Hellfire"
            | "Moonlight" => Self::Skill,
            "Ultimate" | "Ultimate_Blast" | "MoonlightUlt" => Self::Ultimate,
            "AdditionalDamage" | "Additional" | "SwordStance" => Self::Additional,
            "FollowUpAttack" | "FollowUp" | "Follow-Up" | "YanqingFollowUp" | "KarmaFollowUp"
            | "AutarkyFollowUp" | "AutoSkill_FollowUp" => Self::FollowUp,
            "MemospriteSkill" | "MemospriteUltimate" | "Servant" => Self::Servant,
            "True" => Self::True,
            "Break" | "BreakDamage" | "SuperBreak" => Self::Break,
            "dot" | "DoT" | "DoT_Detonation" => Self::DoT,
            "Technique" => Self::Technique,
            "Elation" | "ElationDamage" | "ElationBasic" | "ElationSkill" | "AhaMoment" => {
                Self::Elation
            }
            _ => Self::Direct,
        }
    }

    pub fn as_veritas_str(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Skill => "Skill",
            Self::Ultimate => "Ultimate",
            Self::Additional => "Additional",
            Self::FollowUp => "Follow-Up",
            Self::Servant => "Servant",
            Self::True => "True",
            Self::Break => "Break",
            Self::DoT => "DoT",
            Self::Technique => "Technique",
            Self::Elation => "Elation",
            Self::Direct => "Direct",
        }
    }
}

/// Official `InsertAbilityPriority.PriorityKeys` table lookup (zero allocation, compile-time match).
#[inline]
pub fn insert_ability_priority(key: &str) -> Option<i32> {
    match key {
        "Highest" => Some(0),
        "LevelPerformAvatarInsert" => Some(14),
        "LevelPerformAvatar" => Some(15),
        "LevelPerformMonster" => Some(25),
        "MonsterForceKill" => Some(34),
        "MonsterChangePhase" => Some(35),
        "UseElationSkill" => Some(44),
        "AvatarReviveSelf" => Some(45),
        "AvatarHealSelf" => Some(48),
        "AvatarReviveOthers" => Some(55),
        "AvatarHealOthers" => Some(58),
        "MonsterBattleCry" => Some(60),
        "MonsterChangeState" => Some(62),
        "DuringElationTime_MonsterReviveSelf" => Some(71),
        "DuringElationTime_MonsterHealSelf" => Some(72),
        "DuringElationTime_MonsterReviveOthers" => Some(73),
        "DuringElationTime_MonsterHealOthers" => Some(74),
        "DuringElationTime_MonsterBuffSelf_Elation" => Some(75),
        "DuringElationTime_MonsterBuffOthers_Elation" => Some(76),
        "DuringElationTime_MonsterDeathRattleByLevel" => Some(77),
        "DuringElationTime_MonsterDeathRattleTogether" => Some(78),
        "DuringElationTime_MonsterDeathRattle" => Some(79),
        "DuringElationTime_MonsterSummon" => Some(80),
        "DuringElationTime_UseElationSkill" => Some(81),
        "AvatarBuffSelf" => Some(85),
        "AvatarInsertAttackSelf" => Some(95),
        "AvatarInsertAttackSelfResolve" => Some(96),
        "AvatarBuffOthers" => Some(125),
        "AvatarInsertAttackOthers" => Some(135),
        "AvatarInsertAttackOthersResolve" => Some(136),
        "PROG_AvatarLowest" => Some(145),
        "MonsterReviveSelf" => Some(165),
        "MonsterHealSelf" => Some(168),
        "MonsterReviveOthers" => Some(175),
        "MonsterHealOthers" => Some(178),
        "MonsterBuffSelf" => Some(185),
        "MonsterBuffSelf_Elation" => Some(186),
        "MonsterInsertAttackSelf" => Some(195),
        "MonsterInsertAttackSelfResolve" => Some(196),
        "MonsterBuffOthers" => Some(225),
        "MonsterBuffOthers_Elation" => Some(226),
        "MonsterInsertAttackOthers" => Some(235),
        "MonsterInsertAttackOthersResolve" => Some(236),
        "MonsterDeathRattleByLevel" => Some(243),
        "MonsterDeathRattleTogether" => Some(244),
        "MonsterDeathRattle" => Some(245),
        "MonsterSummon" => Some(246),
        "PROG_MonsterLowest" => Some(247),
        "PROG_DynamicLowest" | "PROG_Default" => Some(999999),
        _ => None,
    }
}

/// Internal scheduler action & `InsertActionPriority` lookup.
#[inline]
pub fn internal_scheduler_priority(key: &str) -> Option<i32> {
    match key {
        "StartElationTime" => Some(50),
        "RestartElationTime" => Some(51),
        "EndElationTime" => Some(82),
        "AutoUseUltraSkill" => Some(250),
        "Character_ChainSkill" => Some(300),
        "Character_AssistSkill" => Some(301),
        "Summon_Activity" => Some(302),
        "ElationTime" => Some(303),
        "Windfury" => Some(304),
        "SkillInterception" => Some(305),
        _ => None,
    }
}

#[inline]
pub fn is_follow_up_key(key: &str) -> bool {
    matches!(
        key,
        "AvatarInsertAttackSelf"
            | "AvatarInsertAttackSelfResolve"
            | "AvatarInsertAttackOthers"
            | "AvatarInsertAttackOthersResolve"
    )
}

#[inline]
fn is_deathrattle_raw(key: &str) -> bool {
    matches!(
        key,
        "MonsterForceKill"
            | "MonsterDeathRattleByLevel"
            | "MonsterDeathRattleTogether"
            | "MonsterDeathRattle"
            | "DuringElationTime_MonsterDeathRattleByLevel"
            | "DuringElationTime_MonsterDeathRattleTogether"
            | "DuringElationTime_MonsterDeathRattle"
    )
}

#[inline]
fn is_summon_raw(key: &str) -> bool {
    matches!(key, "MonsterSummon" | "DuringElationTime_MonsterSummon")
}

#[inline]
pub fn resolve_effective_priority_key<'a, S: BuildHasher>(
    key: Option<&'a str>,
    overrides: &'a HashMap<String, String, S>,
) -> Option<&'a str> {
    let k = key.filter(|s| !s.is_empty())?;
    Some(overrides.get(k).map(|v| v.as_str()).unwrap_or(k))
}

#[inline]
pub fn resolve_priority_rank<S: BuildHasher>(
    key: Option<&str>,
    overrides: &HashMap<String, String, S>,
    fallback_preempt: bool,
    fallback_immediate_priority: i32,
) -> i32 {
    if let Some(eff) = resolve_effective_priority_key(key, overrides) {
        if let Some(r) = insert_ability_priority(eff) {
            return r;
        }
        if let Some(r) = internal_scheduler_priority(eff) {
            return r;
        }
        return 310;
    }
    let hi = if fallback_preempt { 70 } else { 99 };
    let clamped = fallback_immediate_priority.clamp(0, hi);
    if fallback_preempt {
        10 + clamped
    } else {
        300 + clamped
    }
}

#[inline]
pub fn is_deathrattle_priority_key<S: BuildHasher>(
    key: Option<&str>,
    overrides: Option<&HashMap<String, String, S>>,
) -> bool {
    let Some(k) = key.filter(|s| !s.is_empty()) else {
        return false;
    };
    if is_deathrattle_raw(k) {
        return true;
    }
    if let Some(ov) = overrides {
        if let Some(eff) = ov.get(k) {
            return is_deathrattle_raw(eff);
        }
    }
    false
}

#[inline]
fn is_elation_skill_raw(key: &str) -> bool {
    matches!(key, "UseElationSkill" | "DuringElationTime_UseElationSkill")
}

#[inline]
pub fn is_summon_priority_key<S: BuildHasher>(
    key: Option<&str>,
    overrides: Option<&HashMap<String, String, S>>,
) -> bool {
    let Some(k) = key.filter(|s| !s.is_empty()) else {
        return false;
    };
    if is_summon_raw(k) {
        return true;
    }
    if let Some(ov) = overrides {
        if let Some(eff) = ov.get(k) {
            return is_summon_raw(eff);
        }
    }
    false
}

#[inline]
pub fn is_elation_skill_priority_key<S: BuildHasher>(
    key: Option<&str>,
    overrides: Option<&HashMap<String, String, S>>,
) -> bool {
    let Some(k) = key.filter(|s| !s.is_empty()) else {
        return false;
    };
    if is_elation_skill_raw(k) {
        return true;
    }
    if let Some(ov) = overrides {
        if let Some(eff) = ov.get(k) {
            return is_elation_skill_raw(eff);
        }
    }
    false
}

#[inline]
pub fn classify_insert_ability_category(prio_key: &str) -> ActionScheduleCategory {
    if is_follow_up_key(prio_key) || prio_key == "Character_ChainSkill" {
        ActionScheduleCategory::FollowUp
    } else {
        ActionScheduleCategory::ImmediateExtraTurn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_priority_ordering_and_override() {
        let mut overrides = HashMap::new();
        assert_eq!(resolve_priority_rank(Some("Highest"), &overrides, false, 10), 0);
        assert_eq!(
            resolve_priority_rank(Some("MonsterDeathRattle"), &overrides, false, 10),
            245
        );
        assert_eq!(
            resolve_priority_rank(Some("MonsterSummon"), &overrides, false, 10),
            246
        );
        assert!(is_deathrattle_priority_key(Some("MonsterDeathRattle"), Some(&overrides)));
        assert!(is_summon_priority_key(Some("MonsterSummon"), Some(&overrides)));

        overrides.insert(
            "MonsterDeathRattle".to_string(),
            "DuringElationTime_MonsterDeathRattle".to_string(),
        );
        assert_eq!(
            resolve_priority_rank(Some("MonsterDeathRattle"), &overrides, false, 10),
            79
        );
        assert!(is_deathrattle_priority_key(Some("MonsterDeathRattle"), Some(&overrides)));
    }
}
