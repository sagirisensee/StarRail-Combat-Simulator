//! Mechanical RNG truth extraction (`AutoRngOracle`) from a parsed V2 battle log.

use crate::v2_log::V2BattleLog;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;

/// Extracted ground-truth RNG sequences & per-AV damage ledger for deterministic replay.
#[derive(Debug, Clone, Default)]
pub struct AutoRngOracle {
    /// Per `(attacker_uid, ability_name)` ordered crit flags for player-side hits.
    pub crit_queues: FxHashMap<(i64, String), Vec<bool>>,
    /// Ordered mid-battle summoned `monster_id`s from `OnInitializeEnemy`.
    pub summon_monster_ids: Vec<i64>,
    /// Per `action_id` ordered player target UIDs hit by enemy attacks.
    pub enemy_hit_targets_by_action: BTreeMap<i64, Vec<i64>>,
    /// Ground-truth total player damage grouped by rounded AV (centi-AV key = `(av * 100.0).round() as i64`).
    pub gt_player_damage_by_av: BTreeMap<i64, f64>,
    /// Total ground-truth player-to-enemy damage across the whole battle.
    pub gt_total_player_damage: f64,
}

impl AutoRngOracle {
    pub fn from_v2_log(log: &V2BattleLog) -> Self {
        let mut oracle = Self::default();

        for sp in &log.enemy_spawns {
            if sp.is_mid_battle_summon {
                oracle.summon_monster_ids.push(sp.monster_id);
            }
        }

        for dmg in &log.damages {
            if dmg.attacker_team == "Player" && dmg.target_team == "Enemy" {
                oracle
                    .crit_queues
                    .entry((dmg.attacker_uid, dmg.ability_name.clone()))
                    .or_default()
                    .push(dmg.is_crit);
                let av_key = (dmg.av * 100.0).round() as i64;
                let total_hit = dmg.damage + dmg.overkill_damage;
                *oracle.gt_player_damage_by_av.entry(av_key).or_insert(0.0) += total_hit;
                oracle.gt_total_player_damage += total_hit;
            } else if dmg.attacker_team == "Enemy" && dmg.target_team == "Player" {
                oracle
                    .enemy_hit_targets_by_action
                    .entry(dmg.action_id)
                    .or_default()
                    .push(dmg.target_uid);
            }
        }

        oracle
    }
}
