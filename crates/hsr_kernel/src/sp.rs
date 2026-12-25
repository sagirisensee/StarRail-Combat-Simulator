//! Skill Point (SP) resource pool manager.
//!
//! 1-to-1 parity with `simulator/sp.py`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SPRecord {
    pub av: f64,
    pub actor: String,
    pub change: i32,
    pub action: String,
    pub current: i32,
    pub max_sp: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SPSummary {
    pub current: i32,
    pub max: i32,
    pub total_generated: i32,
    pub total_consumed: i32,
    pub total_wasted: i32,
    pub net_balance: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillPointManager {
    pub max_sp: i32,
    pub current_sp: i32,
    /// Overflow above `max_sp` produced by the most recent positive BP gain.
    /// This is the engine-side `CurrentBP(Dirty)` value: spending BP does not
    /// clear it, while the next positive gain replaces it with that gain's
    /// own overflow (zero when the gain fits below the cap).
    #[serde(default)]
    pub dirty_sp: i32,
    pub total_generated: i32,
    pub total_consumed: i32,
    pub total_wasted: i32,
    pub history: Vec<SPRecord>,
    pub record_history: bool,
}

impl Default for SkillPointManager {
    fn default() -> Self {
        Self::new(3, 5, true)
    }
}

impl SkillPointManager {
    pub fn new(initial_sp: i32, max_sp: i32, record_history: bool) -> Self {
        Self {
            max_sp,
            current_sp: initial_sp.min(max_sp),
            dirty_sp: 0,
            total_generated: 0,
            total_consumed: 0,
            total_wasted: 0,
            history: Vec::new(),
            record_history,
        }
    }

    #[inline]
    pub fn set_max_sp(&mut self, new_max: i32) {
        self.max_sp = new_max;
        if self.current_sp > self.max_sp {
            self.current_sp = self.max_sp;
        }
    }

    #[inline]
    pub fn can_consume(&self, cost: i32) -> bool {
        self.current_sp >= cost
    }

    #[inline]
    pub fn consume(&mut self, cost: i32, actor_name: &str, action_desc: &str, current_av: f64) -> bool {
        if !self.can_consume(cost) {
            return false;
        }
        self.current_sp -= cost;
        self.total_consumed += cost;
        if self.record_history {
            self.history.push(SPRecord {
                av: (current_av * 100.0).round_ties_even() / 100.0,
                actor: actor_name.to_string(),
                change: -cost,
                action: action_desc.to_string(),
                current: self.current_sp,
                max_sp: self.max_sp,
            });
        }
        true
    }

    #[inline]
    pub fn generate(&mut self, amount: i32, actor_name: &str, action_desc: &str, current_av: f64) -> i32 {
        let actual_gain = amount.min(self.max_sp - self.current_sp);
        let wasted = amount - actual_gain;
        self.current_sp += actual_gain;
        self.dirty_sp = wasted.max(0);
        self.total_generated += amount;
        self.total_wasted += wasted;

        if self.record_history {
            let desc = if wasted > 0 {
                format!("{action_desc} (溢出浪费 {wasted} 点!)")
            } else {
                action_desc.to_string()
            };
            self.history.push(SPRecord {
                av: (current_av * 100.0).round_ties_even() / 100.0,
                actor: actor_name.to_string(),
                change: actual_gain,
                action: desc,
                current: self.current_sp,
                max_sp: self.max_sp,
            });
        }
        actual_gain
    }

    #[inline]
    pub fn get_summary(&self) -> SPSummary {
        SPSummary {
            current: self.current_sp,
            max: self.max_sp,
            total_generated: self.total_generated,
            total_consumed: self.total_consumed,
            total_wasted: self.total_wasted,
            net_balance: self.total_generated - self.total_consumed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sp_consume_generate_overflow() {
        let mut sp = SkillPointManager::new(3, 5, true);
        assert!(sp.consume(1, "A", "施放战技", 10.125));
        assert_eq!(sp.current_sp, 2);
        let gained = sp.generate(4, "B", "终结技回点", 12.0);
        assert_eq!(gained, 3);
        assert_eq!(sp.current_sp, 5);
        assert_eq!(sp.total_wasted, 1);
        assert!(!sp.consume(6, "A", "超额", 15.0));
        let summary = sp.get_summary();
        assert_eq!(summary.net_balance, 3);
    }

    #[test]
    fn test_dirty_bp_tracks_latest_gain_overflow_until_recovery() {
        let mut sp = SkillPointManager::new(7, 11, false);
        assert_eq!(sp.dirty_sp, 0);

        // Ultimate gain 6 with 4 slots free banks 2 overflow points.
        assert_eq!(sp.generate(6, "Sparkle", "Ultimate", 1.0), 4);
        assert_eq!((sp.current_sp, sp.max_sp, sp.dirty_sp), (11, 11, 2));

        // Spending opens slots but does not erase the pending overflow marker.
        assert!(sp.consume(5, "Archer", "Skill", 2.0));
        assert_eq!((sp.current_sp, sp.dirty_sp), (6, 2));

        // The recovery grant fits under the cap and replaces Dirty with zero.
        assert_eq!(sp.generate(1, "Sparkle", "ExtraBPRecovery", 3.0), 1);
        assert_eq!((sp.current_sp, sp.dirty_sp), (7, 0));

        // A new overflowing grant records the overflow of that grant only.
        assert_eq!(sp.generate(6, "Sparkle", "UltimateAgain", 4.0), 4);
        assert_eq!((sp.current_sp, sp.dirty_sp), (11, 2));
        // A subsequent gain with zero free space records that whole gain.
        assert_eq!(sp.generate(1, "Sparkle", "ExtraBPAtCap", 5.0), 0);
        assert_eq!((sp.current_sp, sp.dirty_sp), (11, 1));
    }
}
