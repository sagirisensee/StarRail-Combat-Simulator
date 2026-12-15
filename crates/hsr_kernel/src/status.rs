//! Dynamic status (Buff/Debuff) and stat calculation pipeline (`StatusManager`).
//!
//! 1-to-1 parity with `simulator/status.py`:
//! - 4 duration clocks (`TargetTurnStart`, `TargetTurnEnd`, `CasterTurnEnd`, `CasterTurnStart`)
//! - 4 stack policies (`Replace`, `Refresh`, `Stack`, `Independent`)
//! - Parent-child status linkage with iterative BFS transitive closure removal
//! - Bitflag `StatusTagMask` for zero-allocation tag filtering in hot loops
//! - Exact `calculate_stat` formula + `snap_break_effect` (0.1% grid within ±1e-4)

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const BREAK_EFFECT_SNAP_TOL: f64 = 1e-4;

/// Exact parity with `simulator/status.py::snap_break_effect`.
#[inline]
pub fn snap_break_effect(val: f64) -> f64 {
    let nearest = (val * 1000.0).round_ties_even() / 1000.0;
    if (val - nearest).abs() < BREAK_EFFECT_SNAP_TOL {
        nearest
    } else {
        val
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum DurationTiming {
    TargetTurnStart = 1,
    TargetTurnEnd = 2,
    CasterTurnEnd = 3,
    CasterTurnStart = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StackPolicy {
    Replace = 1,
    Refresh = 2,
    Stack = 3,
    Independent = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StatusCategory {
    Buff = 1,
    Debuff = 2,
    Other = 3,
}

impl StatusCategory {
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "debuff" => Self::Debuff,
            "other" => Self::Other,
            _ => Self::Buff,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StatType {
    Speed = 0,
    AtkBase = 1,
    AtkPercent = 2,
    CritRate = 3,
    CritDmg = 4,
    DmgBoost = 5,
    DefShred = 6,
    ResPen = 7,
    BreakEffect = 8,
    BreakEfficiency = 9,
    Elation = 10,
    ElationExtra = 11,
    DefBase = 12,
    Def = 13,
    DefPercent = 14,
    MaxHpPercent = 15,
    EffectRes = 16,
    Aggro = 17,
    BreakVuln = 18,
    Atk = 19,
    Vulnerability = 20,
    Err = 21,
    Ehr = 22,
    OutgoingHealing = 23,
    Fatigue = 24,
}

impl StatType {
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s {
            "speed" | "SPEED" => Some(Self::Speed),
            "atk_base" | "ATK_BASE" => Some(Self::AtkBase),
            "atk_pct" | "ATK_PERCENT" => Some(Self::AtkPercent),
            "atk" | "ATK" => Some(Self::Atk),
            "crit_rate" | "CRIT_RATE" => Some(Self::CritRate),
            "crit_dmg" | "CRIT_DMG" => Some(Self::CritDmg),
            "dmg_boost" | "DMG_BOOST" => Some(Self::DmgBoost),
            "def_shred" | "DEF_SHRED" => Some(Self::DefShred),
            "res_pen" | "RES_PEN" => Some(Self::ResPen),
            "break_effect" | "BREAK_EFFECT" => Some(Self::BreakEffect),
            "break_eff" | "BREAK_EFFICIENCY" => Some(Self::BreakEfficiency),
            "elation" | "ELATION" => Some(Self::Elation),
            "elation_extra" | "ELATION_EXTRA" => Some(Self::ElationExtra),
            "def_base" | "DEF_BASE" => Some(Self::DefBase),
            "def" | "DEF" => Some(Self::Def),
            "def_pct" | "DEF_PERCENT" => Some(Self::DefPercent),
            "max_hp_pct" | "MAX_HP_PERCENT" => Some(Self::MaxHpPercent),
            "effect_res" | "EFFECT_RES" => Some(Self::EffectRes),
            "aggro" | "AGGRO" => Some(Self::Aggro),
            "break_vuln" | "BREAK_VULN" => Some(Self::BreakVuln),
            "vulnerability" | "VULNERABILITY" | "DMG_VULNERABILITY" => Some(Self::Vulnerability),
            "err" | "ERR" => Some(Self::Err),
            "ehr" | "EHR" => Some(Self::Ehr),
            "outgoing_healing" | "OUTGOING_HEALING" | "HEAL_BOOST" => Some(Self::OutgoingHealing),
            "fatigue" | "FATIGUE" => Some(Self::Fatigue),
            _ => None,
        }
    }

    #[inline]
    pub fn is_atk(self) -> bool {
        matches!(self, Self::AtkBase | Self::AtkPercent | Self::Atk)
    }

    #[inline]
    pub fn is_def(self) -> bool {
        matches!(self, Self::DefPercent | Self::Def | Self::DefBase)
    }

    #[inline]
    pub fn is_additive(self) -> bool {
        matches!(
            self,
            Self::CritRate
                | Self::CritDmg
                | Self::DmgBoost
                | Self::ResPen
                | Self::Vulnerability
                | Self::BreakEffect
                | Self::DefShred
                | Self::OutgoingHealing
                | Self::EffectRes
                | Self::Ehr
                | Self::Err
                | Self::Elation
                | Self::ElationExtra
                | Self::Fatigue
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ModifierOp {
    Add = 1,
    Percent = 2,
}

/// Bitmask for `StatusTag` (11 semantic tags in `simulator/status.py::StatusTag`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StatusTagMask(pub u16);

impl StatusTagMask {
    pub const NONE: Self = Self(0);
    pub const AURA_SHARED: u16 = 1 << 0;
    pub const FIELD_AURA: u16 = 1 << 1;
    pub const TARGET_DEBUFF: u16 = 1 << 2;
    pub const AURA_STATIC: u16 = 1 << 3;
    pub const PERSONAL_DURATION: u16 = 1 << 4;
    pub const MEMOSPRITE_ONLY: u16 = 1 << 5;
    pub const CHARACTER_ONLY: u16 = 1 << 6;
    pub const EXCLUDE_FROM_STAT_TRANSFERS: u16 = 1 << 7;
    pub const CANNOT_ADVANCE_OTHER_ALLIES: u16 = 1 << 8;
    pub const UNDISPELLABLE: u16 = 1 << 9;
    pub const SUPPRESS_STATUS_APPLY_EVENT: u16 = 1 << 10;

    pub fn from_tag_str(tag: &str) -> u16 {
        match tag {
            "aura_shared" => Self::AURA_SHARED,
            "field_aura" => Self::FIELD_AURA,
            "target_debuff" => Self::TARGET_DEBUFF,
            "aura_static" => Self::AURA_STATIC,
            "personal_duration" => Self::PERSONAL_DURATION,
            "memosprite_only" => Self::MEMOSPRITE_ONLY,
            "character_only" => Self::CHARACTER_ONLY,
            "exclude_from_stat_transfers" => Self::EXCLUDE_FROM_STAT_TRANSFERS,
            "cannot_advance_other_allies" => Self::CANNOT_ADVANCE_OTHER_ALLIES,
            "undispellable" => Self::UNDISPELLABLE,
            "suppress_status_apply_event" => Self::SUPPRESS_STATUS_APPLY_EVENT,
            _ => 0,
        }
    }

    pub fn from_tags<'a>(tags: impl IntoIterator<Item = &'a str>) -> Self {
        let mut bits = 0u16;
        for t in tags {
            bits |= Self::from_tag_str(t);
        }
        Self(bits)
    }

    #[inline]
    pub fn contains_any(self, mask: Self) -> bool {
        (self.0 & mask.0) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StatModifier {
    pub stat: StatType,
    pub op: ModifierOp,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusInstance {
    pub uid: u64,
    pub id: String,
    pub name: String,
    pub source_name: String,
    pub target_name: String,
    pub duration: Option<i32>,
    pub timing: DurationTiming,
    pub modifiers: Vec<StatModifier>,
    pub stacks: i32,
    pub max_stacks: i32,
    pub stack_policy: StackPolicy,
    pub skip_current_clock: bool,
    pub category: StatusCategory,
    pub tags: StatusTagMask,
    pub parent_key: Option<String>,
    pub parent_target_name: Option<String>,
}

impl StatusInstance {
    #[inline]
    pub fn is_expired(&self) -> bool {
        matches!(self.duration, Some(d) if d <= 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusError {
    IncompleteParentLinkage,
    SelfDependency,
}

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StatusError::IncompleteParentLinkage => {
                write!(f, "parent_key and parent_target_name must both be set or both None")
            }
            StatusError::SelfDependency => {
                write!(f, "status cannot declare itself as its own parent")
            }
        }
    }
}

impl std::error::Error for StatusError {}

#[derive(Debug, Default, Clone)]
pub struct StatusManager {
    statuses: FxHashMap<String, Vec<u64>>,
    next_uid: u64,
    by_uid: FxHashMap<u64, StatusInstance>,
    by_key: FxHashMap<(String, String), FxHashSet<u64>>,
    parent_of: FxHashMap<u64, u64>,
    children_of: FxHashMap<u64, FxHashSet<u64>>,
    pub stat_epoch: u64,
}

impl StatusManager {
    pub fn new() -> Self {
        Self {
            statuses: FxHashMap::default(),
            next_uid: 1,
            by_uid: FxHashMap::default(),
            by_key: FxHashMap::default(),
            parent_of: FxHashMap::default(),
            children_of: FxHashMap::default(),
            stat_epoch: 0,
        }
    }

    pub fn add_status(&mut self, mut status: StatusInstance) -> Result<Option<u64>, StatusError> {
        let has_p_key = status.parent_key.as_deref().is_some_and(|s| !s.is_empty());
        let has_p_tgt = status
            .parent_target_name
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        if has_p_key != has_p_tgt {
            return Err(StatusError::IncompleteParentLinkage);
        }

        let mut parent_uid: Option<u64> = None;
        if has_p_key && has_p_tgt {
            let p_key = status.parent_key.as_deref().unwrap();
            let p_tgt = status.parent_target_name.as_deref().unwrap();
            if p_tgt == status.target_name && p_key == status.id {
                return Err(StatusError::SelfDependency);
            }
            let key = (p_tgt.to_string(), p_key.to_string());
            match self.by_key.get(&key).and_then(|s| s.iter().next().copied()) {
                Some(puid) => parent_uid = Some(puid),
                None => return Ok(None), // Parent missing -> reject gracefully per contract
            }
        }

        let target_name = status.target_name.clone();
        let existing_uid = if status.stack_policy != StackPolicy::Independent {
            self.statuses
                .get(&target_name)
                .and_then(|uids| {
                    uids.iter()
                        .copied()
                        .find(|u| self.by_uid.get(u).is_some_and(|s| s.id == status.id))
                })
        } else {
            None
        };

        if let Some(uid) = existing_uid {
            match status.stack_policy {
                StackPolicy::Replace => {
                    if let Some(existing) = self.by_uid.get_mut(&uid) {
                        existing.modifiers = status.modifiers;
                        if let Some(new_dur) = status.duration {
                            if let Some(old_dur) = existing.duration {
                                existing.duration = Some(old_dur.max(new_dur));
                            }
                        }
                        existing.stacks = existing.max_stacks.min(existing.stacks.max(status.stacks));
                        existing.skip_current_clock =
                            status.skip_current_clock || existing.skip_current_clock;
                        if status.tags.0 != 0 {
                            existing.tags = status.tags;
                        }
                    }
                    if let Some(old_p) = self.parent_of.remove(&uid) {
                        if let Some(ch) = self.children_of.get_mut(&old_p) {
                            ch.remove(&uid);
                        }
                    }
                    if let Some(puid) = parent_uid {
                        self.parent_of.insert(uid, puid);
                        self.children_of.entry(puid).or_default().insert(uid);
                    }
                }
                StackPolicy::Stack => {
                    if let Some(existing) = self.by_uid.get_mut(&uid) {
                        existing.stacks = existing.max_stacks.min(existing.stacks + status.stacks);
                        if let Some(new_dur) = status.duration {
                            existing.duration = Some(existing.duration.unwrap_or(0).max(new_dur));
                        }
                    }
                }
                StackPolicy::Refresh => {
                    if let Some(existing) = self.by_uid.get_mut(&uid) {
                        if let Some(new_dur) = status.duration {
                            existing.duration = Some(existing.duration.unwrap_or(0).max(new_dur));
                        }
                    }
                }
                StackPolicy::Independent => {}
            }
            self.stat_epoch = self.stat_epoch.wrapping_add(1);
            return Ok(Some(uid));
        }

        let uid = self.next_uid;
        self.next_uid += 1;
        status.uid = uid;
        let sid = status.id.clone();
        self.by_uid.insert(uid, status);
        self.by_key
            .entry((target_name.clone(), sid))
            .or_default()
            .insert(uid);
        if let Some(puid) = parent_uid {
            self.parent_of.insert(uid, puid);
            self.children_of.entry(puid).or_default().insert(uid);
        }
        self.statuses.entry(target_name).or_default().push(uid);
        self.stat_epoch = self.stat_epoch.wrapping_add(1);
        Ok(Some(uid))
    }

    pub fn remove_closure(&mut self, root_uids: &[u64]) -> Vec<StatusInstance> {
        if root_uids.is_empty() {
            return Vec::new();
        }
        let mut closure = FxHashSet::default();
        let mut queue = VecDeque::new();
        for &u in root_uids {
            queue.push_back(u);
        }
        while let Some(curr) = queue.pop_front() {
            if !closure.insert(curr) {
                continue;
            }
            if let Some(children) = self.children_of.get(&curr) {
                for &c in children {
                    if !closure.contains(&c) {
                        queue.push_back(c);
                    }
                }
            }
        }

        let mut removed = Vec::with_capacity(closure.len());
        let mut touched_targets = FxHashSet::default();
        for &u in &closure {
            if let Some(st) = self.by_uid.remove(&u) {
                let key = (st.target_name.clone(), st.id.clone());
                if let Some(set) = self.by_key.get_mut(&key) {
                    set.remove(&u);
                    if set.is_empty() {
                        self.by_key.remove(&key);
                    }
                }
                if let Some(p) = self.parent_of.remove(&u) {
                    if let Some(ch) = self.children_of.get_mut(&p) {
                        ch.remove(&u);
                    }
                }
                self.children_of.remove(&u);
                touched_targets.insert(st.target_name.clone());
                removed.push(st);
            }
        }
        for tgt in touched_targets {
            if let Some(list) = self.statuses.get_mut(&tgt) {
                list.retain(|u| !closure.contains(u));
            }
        }
        if !removed.is_empty() {
            self.stat_epoch = self.stat_epoch.wrapping_add(1);
        }
        removed
    }

    pub fn remove_status(&mut self, target_name: &str, status_id: &str) -> Vec<StatusInstance> {
        let key = (target_name.to_string(), status_id.to_string());
        let roots: Vec<u64> = self
            .by_key
            .get(&key)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        self.remove_closure(&roots)
    }

    pub fn remove_all_for_target(&mut self, target_name: &str) -> Vec<StatusInstance> {
        let roots: Vec<u64> = self.statuses.get(target_name).cloned().unwrap_or_default();
        self.remove_closure(&roots)
    }

    #[inline]
    pub fn has_status(&self, target_name: &str, status_id: &str) -> bool {
        self.statuses.get(target_name).is_some_and(|uids| {
            uids.iter()
                .any(|u| self.by_uid.get(u).is_some_and(|s| s.id == status_id))
        })
    }

    pub fn get_status(&self, target_name: &str, status_id: &str) -> Option<&StatusInstance> {
        self.statuses.get(target_name).and_then(|uids| {
            uids.iter()
                .filter_map(|u| self.by_uid.get(u))
                .find(|s| s.id == status_id)
        })
    }

    pub fn tick_on_turn_begin(&mut self, actor_name: &str) -> Vec<StatusInstance> {
        let mut removed = self.tick_and_clean(|s| {
            s.target_name == actor_name && s.timing == DurationTiming::TargetTurnStart
        });
        removed.extend(self.tick_and_clean(|s| {
            s.source_name == actor_name && s.timing == DurationTiming::CasterTurnStart
        }));
        removed
    }

    pub fn tick_on_turn_end(&mut self, actor_name: &str) -> Vec<StatusInstance> {
        let mut removed = self.tick_and_clean(|s| {
            s.target_name == actor_name && s.timing == DurationTiming::TargetTurnEnd
        });
        removed.extend(self.tick_and_clean(|s| {
            s.source_name == actor_name && s.timing == DurationTiming::CasterTurnEnd
        }));
        removed
    }

    fn tick_and_clean<F: Fn(&StatusInstance) -> bool>(&mut self, cond: F) -> Vec<StatusInstance> {
        if self.by_uid.is_empty() {
            return Vec::new();
        }
        let mut expired_roots = Vec::new();
        for (&uid, s) in self.by_uid.iter_mut() {
            if s.is_expired() {
                expired_roots.push(uid);
                continue;
            }
            if !cond(s) {
                continue;
            }
            if s.skip_current_clock {
                s.skip_current_clock = false;
                continue;
            }
            if let Some(ref mut dur) = s.duration {
                *dur -= 1;
                if *dur <= 0 {
                    expired_roots.push(uid);
                }
            }
        }
        self.remove_closure(&expired_roots)
    }

    /// Exact parity with `simulator/status.py::StatusManager::calculate_stat`.
    /// Accepts optional `(vm_flat, vm_pct)` sums from `ModifierEngine` so Phase 2 integrates seamlessly.
    #[inline]
    pub fn calculate_stat(
        &self,
        entity_name: &str,
        base_val: f64,
        stat_type: StatType,
        white_base: f64,
        exclude_tags: StatusTagMask,
        category: Option<StatusCategory>,
        snap: bool,
        vm_extra: (f64, f64),
    ) -> f64 {
        let mut flat_sum = vm_extra.0;
        let mut pct_sum = vm_extra.1;

        if let Some(uids) = self.statuses.get(entity_name) {
            for &uid in uids {
                let Some(st) = self.by_uid.get(&uid) else {
                    continue;
                };
                if let Some(cat) = category {
                    if st.category != cat {
                        continue;
                    }
                }
                if exclude_tags.0 != 0 && st.tags.contains_any(exclude_tags) {
                    continue;
                }
                let stacks = st.stacks as f64;
                for m in &st.modifiers {
                    let total = m.value * stacks;
                    if stat_type.is_atk() {
                        if m.stat.is_atk() {
                            match m.op {
                                ModifierOp::Add => {
                                    if matches!(m.stat, StatType::AtkPercent | StatType::Atk) {
                                        pct_sum += total;
                                    } else {
                                        flat_sum += total;
                                    }
                                }
                                ModifierOp::Percent => pct_sum += total,
                            }
                        }
                    } else if stat_type == StatType::Speed && m.stat == StatType::Speed {
                        match m.op {
                            ModifierOp::Add => flat_sum += total,
                            ModifierOp::Percent => pct_sum += total,
                        }
                    } else if stat_type.is_def() && m.stat.is_def() {
                        match m.op {
                            ModifierOp::Add => flat_sum += total,
                            ModifierOp::Percent => pct_sum += total,
                        }
                    } else if stat_type == StatType::MaxHpPercent && m.stat == StatType::MaxHpPercent {
                        match m.op {
                            ModifierOp::Percent => pct_sum += total,
                            ModifierOp::Add => {
                                if total > 1.0 {
                                    flat_sum += total;
                                } else {
                                    pct_sum += total;
                                }
                            }
                        }
                    } else if m.stat == stat_type {
                        match m.op {
                            ModifierOp::Add => flat_sum += total,
                            ModifierOp::Percent => pct_sum += total,
                        }
                    }
                }
            }
        }

        if stat_type.is_atk()
            || stat_type == StatType::Speed
            || stat_type.is_def()
            || stat_type == StatType::MaxHpPercent
        {
            let eff_base = if white_base > 0.0 { white_base } else { base_val };
            base_val + (eff_base * pct_sum) + flat_sum
        } else if stat_type.is_additive() {
            let val = base_val + flat_sum + pct_sum;
            if snap
                && stat_type == StatType::BreakEffect
                && !exclude_tags.contains_any(StatusTagMask(StatusTagMask::EXCLUDE_FROM_STAT_TRANSFERS))
            {
                return snap_break_effect(val);
            }
            val
        } else {
            (base_val + flat_sum) * (1.0 + pct_sum)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_status(id: &str, src: &str, tgt: &str, dur: Option<i32>, mods: Vec<StatModifier>) -> StatusInstance {
        StatusInstance {
            uid: 0,
            id: id.to_string(),
            name: id.to_string(),
            source_name: src.to_string(),
            target_name: tgt.to_string(),
            duration: dur,
            timing: DurationTiming::TargetTurnEnd,
            modifiers: mods,
            stacks: 1,
            max_stacks: 3,
            stack_policy: StackPolicy::Replace,
            skip_current_clock: false,
            category: StatusCategory::Buff,
            tags: StatusTagMask::NONE,
            parent_key: None,
            parent_target_name: None,
        }
    }

    #[test]
    fn test_parent_child_cascade_and_stat_calc() {
        let mut mgr = StatusManager::new();
        let host = mk_status(
            "HostAura",
            "Robin",
            "Robin",
            Some(1),
            vec![StatModifier {
                stat: StatType::AtkPercent,
                op: ModifierOp::Percent,
                value: 0.50,
            }],
        );
        mgr.add_status(host).unwrap();

        let mut child = mk_status(
            "ChildBuff",
            "Robin",
            "DPS",
            None,
            vec![StatModifier {
                stat: StatType::CritDmg,
                op: ModifierOp::Add,
                value: 0.40,
            }],
        );
        child.parent_key = Some("HostAura".to_string());
        child.parent_target_name = Some("Robin".to_string());
        mgr.add_status(child).unwrap();

        assert!(mgr.has_status("DPS", "ChildBuff"));
        let atk = mgr.calculate_stat(
            "Robin",
            2500.0,
            StatType::AtkBase,
            1200.0,
            StatusTagMask::NONE,
            None,
            true,
            (0.0, 0.0),
        );
        assert!((atk - 3100.0).abs() < 1e-9);

        // Robin turn ends -> HostAura expires -> ChildBuff cascades away
        let expired = mgr.tick_on_turn_end("Robin");
        assert_eq!(expired.len(), 2);
        assert!(!mgr.has_status("Robin", "HostAura"));
        assert!(!mgr.has_status("DPS", "ChildBuff"));
    }

    #[test]
    fn test_break_effect_snap() {
        assert_eq!(snap_break_effect(1.23405), 1.234);
        assert_eq!(snap_break_effect(1.2345), 1.2345);
    }
}
