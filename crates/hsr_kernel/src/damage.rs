//! Pure 8-multiplier Honkai: Star Rail damage pipeline.
//!
//! 1-to-1 numeric parity with `simulator/damage.py::DamageCalculator::calculate`:
//! 1. Base DMG (`base_stat * skill_multiplier + flat_damage`)
//! 2. Crit (`1.0`, `1.0 + crit_dmg`, or expected `1.0 + clamp01(crit_rate) * crit_dmg`)
//! 3. DMG Boost (standard `1 + dmg_boost`, or Elation `(1 + elation) * (1 + 5P/(P+240)) * (1 + elation_extra)`)
//! 4. DEF Mult (`(attacker_lv*10 + 200) / ((attacker_lv*10 + 200) + target_def * max(0, 1 - min(1, def_shred)))`)
//! 5. RES Mult (`clamp(1 - (base_res - res_pen), 0.0, 2.0)`)
//! 6. Vulnerability Mult (`clamp(1 + vuln, 0.0, 3.5)`)
//! 7. Toughness Reduction Mult (`1.0` if ally / broken / deathrattle-bypass else `max(0, 1 - toughness_dmg_reduction)`)
//! 8. Barrier / Stage Independent Reduction & Fatigue Mult

use crate::priority_table::DamageType;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CritMode {
    Sample = 0,
    Expected = 1,
    Always = 2,
    Never = 3,
}

/// Pure numeric input bundle for `DamageCalculator::calculate`.
/// Decoupled from entity/status lookup so it runs with zero allocations in hot loops.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DamageInput {
    pub base_stat: f64,
    pub skill_multiplier: f64,
    pub flat_damage: f64,
    pub attacker_level: i32,
    pub target_level: i32,
    pub target_is_enemy: bool,
    pub attacker_is_enemy: bool,
    /// Used when `target_is_enemy == false` (actual character defense).
    /// When `target_is_enemy == true`, `target_level * 10 + 200` is used.
    pub target_def_override: Option<f64>,
    pub target_base_res: f64,
    pub target_is_broken: bool,
    pub toughness_dmg_reduction: f64,
    pub in_deathrattle_bypass: bool,

    pub crit_rate: f64,
    pub crit_dmg: f64,
    pub force_crit: Option<bool>,
    pub crit_mode: CritMode,
    /// Pre-sampled uniform `[0, 1)` roll when `crit_mode == CritMode::Sample` and `force_crit.is_none()`.
    pub crit_roll: f64,

    pub dmg_boost: f64,
    pub target_def_shred: f64,
    pub attacker_def_ignore: f64,
    pub res_pen: f64,
    pub vuln: f64,

    pub is_true_damage: bool,
    pub ignore_dmg_boost: bool,
    pub damage_type: DamageType,

    pub is_elation_dmg: bool,
    pub elation_val: f64,
    pub elation_extra_val: f64,
    pub elation_point_num: f64,

    pub barrier_guarded: bool,
    pub target_damage_reduction: f64,
    pub fatigue: f64,
    pub min_fatigue_ratio: f64,
    pub level_final_damage_added_ratio: f64,
}

impl Default for DamageInput {
    fn default() -> Self {
        Self {
            base_stat: 1000.0,
            skill_multiplier: 1.0,
            flat_damage: 0.0,
            attacker_level: 80,
            target_level: 90,
            target_is_enemy: true,
            attacker_is_enemy: false,
            target_def_override: None,
            target_base_res: 0.20,
            target_is_broken: false,
            toughness_dmg_reduction: 0.10,
            in_deathrattle_bypass: false,
            crit_rate: 0.05,
            crit_dmg: 0.50,
            force_crit: None,
            crit_mode: CritMode::Sample,
            crit_roll: 0.99,
            dmg_boost: 0.0,
            target_def_shred: 0.0,
            attacker_def_ignore: 0.0,
            res_pen: 0.0,
            vuln: 0.0,
            is_true_damage: false,
            ignore_dmg_boost: false,
            damage_type: DamageType::Direct,
            is_elation_dmg: false,
            elation_val: 0.0,
            elation_extra_val: 0.0,
            elation_point_num: 0.0,
            barrier_guarded: false,
            target_damage_reduction: 0.0,
            fatigue: 0.0,
            min_fatigue_ratio: 0.2,
            level_final_damage_added_ratio: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DamageBreakdown {
    pub base_dmg: f64,
    pub crit_mult: f64,
    pub is_crit: bool,
    pub dmg_boost_mult: f64,
    pub def_mult: f64,
    pub res_mult: f64,
    pub vuln_mult: f64,
    pub reduction_mult: f64,
    pub barrier_mult: f64,
    pub fatigue_mult: f64,
    pub final_damage: f64,

    pub dmg_boost: f64,
    pub def_shred: f64,
    pub eff_res: f64,
    pub elation_point_num: f64,
    pub punchline_mult: f64,
}

#[inline]
pub fn elation_basic_level_damage(level: i32) -> f64 {
    if level <= 0 {
        return 0.0;
    }
    match level {
        1 => 108.0, 2 => 116.0, 3 => 124.0, 4 => 135.05276, 5 => 141.0188,
        6 => 147.04564, 7 => 153.1321, 8 => 159.27693, 9 => 165.47893, 10 => 171.73688,
        11 => 182.98882, 12 => 194.13596, 13 => 205.17833, 14 => 216.11589, 15 => 226.94867,
        16 => 237.67665, 17 => 248.29984, 18 => 258.81824, 19 => 269.23184, 20 => 279.54068,
        21 => 298.66458, 22 => 317.60223, 23 => 336.35364, 24 => 354.9188, 25 => 373.2977,
        26 => 391.49036, 27 => 409.49677, 28 => 427.31693, 29 => 444.9508, 30 => 462.39847,
        31 => 492.85513, 32 => 522.36194, 33 => 550.94666, 34 => 578.6358, 35 => 605.45496,
        36 => 631.4288, 37 => 656.58093, 38 => 680.93427, 39 => 704.51074, 40 => 727.3316,
        41 => 816.248, 42 => 903.5766, 43 => 989.35956, 44 => 1073.6376, 45 => 1156.4498,
        46 => 1237.8344, 47 => 1317.8276, 48 => 1396.4651, 49 => 1473.781, 50 => 1549.8082,
        51 => 1742.1199, 52 => 1929.7411, 53 => 2112.8413, 54 => 2291.582, 55 => 2466.117,
        56 => 2636.593, 57 => 2803.1501, 58 => 2965.9216, 59 => 3125.0356, 60 => 3280.6135,
        61 => 3504.643, 62 => 3723.8022, 63 => 3938.2483, 64 => 4148.132, 65 => 4353.5967,
        66 => 4554.781, 67 => 4751.817, 68 => 4944.832, 69 => 5133.9478, 70 => 5319.2812,
        71 => 5560.609, 72 => 5797.2046, 73 => 6029.206, 74 => 6256.746, 75 => 6479.9517,
        76 => 6698.9463, 77 => 6913.847, 78 => 7124.7686, 79 => 7331.82, 80 => 7535.107,
        81 => 7630.2607, 82 => 7728.936, 83 => 7831.2617, 84 => 7937.374, 85 => 8047.412,
        86 => 8161.5215, 87 => 8279.854, 88 => 8402.563, 89 => 8529.813, 90 => 8661.771,
        91 => 8798.612, 92 => 8940.517, 93 => 9087.671, 94 => 9240.2705, 95 => 9398.516,
        96 => 9562.616, 97 => 9732.788, 98 => 9909.257, 99 => 10092.255, 100 => 10282.023,
        120 => 10282.023,
        _ => 7535.107,
    }
}

#[inline]
pub fn avatar_break_base_damage(level: i32) -> f64 {
    match level {
        81 => 3957.8618,
        82 => 4155.212,
        83 => 4359.864,
        84 => 4572.088,
        85 => 4792.164,
        86 => 5020.3833,
        87 => 5257.047,
        88 => 5502.4663,
        89 => 5756.967,
        90 => 6020.884,
        91 => 6294.5654,
        92 => 6578.3735,
        93 => 6872.6826,
        94 => 7177.881,
        95 => 7494.3716,
        96 => 7822.5723,
        97 => 8162.9165,
        98 => 8515.854,
        99 => 8881.85,
        100 | 120 => 9261.387,
        _ => elation_basic_level_damage(level) * 0.5,
    }
}

pub fn calculate_damage(inp: &DamageInput) -> DamageBreakdown {
    let base_dmg = inp.base_stat * inp.skill_multiplier + inp.flat_damage;

    if inp.is_true_damage {
        return DamageBreakdown {
            base_dmg,
            crit_mult: 1.0,
            is_crit: false,
            dmg_boost_mult: 1.0,
            def_mult: 1.0,
            res_mult: 1.0,
            vuln_mult: 1.0,
            reduction_mult: 1.0,
            barrier_mult: 1.0,
            fatigue_mult: 1.0,
            final_damage: base_dmg,
            dmg_boost: 0.0,
            def_shred: 0.0,
            eff_res: 0.0,
            elation_point_num: 0.0,
            punchline_mult: 1.0,
        };
    }

    // 2. Crit multiplier
    let (is_crit, crit_mult) = if let Some(fc) = inp.force_crit {
        (fc, if fc { 1.0 + inp.crit_dmg } else { 1.0 })
    } else if inp.attacker_is_enemy {
        (false, 1.0)
    } else {
        match inp.crit_mode {
            CritMode::Expected => {
                let eff_cr = inp.crit_rate.clamp(0.0, 1.0);
                (eff_cr >= 0.5, 1.0 + eff_cr * inp.crit_dmg)
            }
            CritMode::Always => (true, 1.0 + inp.crit_dmg),
            CritMode::Never => (false, 1.0),
            CritMode::Sample => {
                let c = (inp.crit_roll < inp.crit_rate) || (inp.crit_rate >= 1.0);
                (c, if c { 1.0 + inp.crit_dmg } else { 1.0 })
            }
        }
    };

    // 3. DMG Boost / Elation multiplier
    let mut elation_pt = 0.0;
    let mut punchline_mult = 1.0;
    let (dmg_boost, dmg_boost_mult) = if inp.ignore_dmg_boost {
        (0.0, 1.0)
    } else if inp.is_elation_dmg {
        let p = (inp.elation_point_num + 1e-9).floor().max(0.0);
        let pm = 1.0 + (5.0 * p) / (p + 240.0);
        let mult = (1.0 + inp.elation_val) * pm * (1.0 + inp.elation_extra_val);
        elation_pt = p;
        punchline_mult = pm;
        (mult - 1.0, mult)
    } else {
        (inp.dmg_boost, 1.0 + inp.dmg_boost)
    };

    // 4. DEF multiplier
    let def_shred = inp.target_def_shred + inp.attacker_def_ignore;
    let target_def_base = if !inp.target_is_enemy {
        inp.target_def_override
            .unwrap_or_else(|| (inp.target_level * 10 + 200) as f64)
    } else {
        (inp.target_level * 10 + 200) as f64
    };
    let effective_def = target_def_base * (1.0 - def_shred.min(1.0)).max(0.0);
    let attacker_factor = (inp.attacker_level * 10 + 200) as f64;
    let def_mult = attacker_factor / (attacker_factor + effective_def);

    // 5. RES multiplier
    let eff_res = inp.target_base_res - inp.res_pen;
    let res_mult = (1.0 - eff_res).clamp(0.0, 2.0);

    // 6. Vulnerability multiplier (capped at 3.5x)
    let vuln_mult = (1.0 + inp.vuln).clamp(0.0, 3.5);

    // 7. Toughness reduction multiplier
    let reduction_mult = if !inp.target_is_enemy || inp.target_is_broken || inp.in_deathrattle_bypass
    {
        1.0
    } else {
        (1.0 - inp.toughness_dmg_reduction).max(0.0)
    };

    // 8. Barrier / stage independent reduction & fatigue
    let mut barrier_mult = if inp.barrier_guarded && inp.damage_type == DamageType::Additional {
        0.25
    } else {
        1.0
    };
    if barrier_mult == 1.0 {
        barrier_mult = (1.0 - inp.target_damage_reduction).max(0.0);
    }

    let fatigue_mult = if !inp.is_elation_dmg && inp.fatigue > 0.0 {
        (1.0 - inp.fatigue.max(0.0)).max(inp.min_fatigue_ratio)
    } else {
        1.0
    };

    let level_final_mult = (1.0 + inp.level_final_damage_added_ratio).max(0.0);

    let final_damage = base_dmg
        * crit_mult
        * dmg_boost_mult
        * def_mult
        * res_mult
        * vuln_mult
        * reduction_mult
        * barrier_mult
        * fatigue_mult
        * level_final_mult;

    DamageBreakdown {
        base_dmg,
        crit_mult,
        is_crit,
        dmg_boost_mult,
        def_mult,
        res_mult,
        vuln_mult,
        reduction_mult,
        barrier_mult,
        fatigue_mult,
        final_damage,
        dmg_boost,
        def_shred,
        eff_res,
        elation_point_num: elation_pt,
        punchline_mult,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_standard_8_multiplier_damage() {
        let inp = DamageInput {
            base_stat: 3000.0,
            skill_multiplier: 2.0,
            flat_damage: 500.0,
            attacker_level: 80,
            target_level: 90,
            target_is_enemy: true,
            target_base_res: 0.20,
            target_is_broken: false,
            force_crit: Some(true),
            crit_dmg: 1.50,
            dmg_boost: 0.80,
            target_def_shred: 0.20,
            attacker_def_ignore: 0.10,
            res_pen: 0.20,
            vuln: 0.30,
            ..Default::default()
        };
        let bd = calculate_damage(&inp);
        assert_eq!(bd.base_dmg, 6500.0);
        assert_eq!(bd.crit_mult, 2.5);
        assert_eq!(bd.dmg_boost_mult, 1.8);
        assert!((bd.def_mult - (1000.0 / (1000.0 + 1100.0 * 0.7))).abs() < 1e-12);
        assert!((bd.res_mult - 1.0).abs() < 1e-12);
        assert!((bd.vuln_mult - 1.3).abs() < 1e-12);
        assert!((bd.reduction_mult - 0.9).abs() < 1e-12);
        let expected = 6500.0 * 2.5 * 1.8 * bd.def_mult * 1.0 * 1.3 * 0.9;
        assert!((bd.final_damage - expected).abs() < 1e-9);
    }

    #[test]
    fn test_elation_damage_and_true_damage() {
        let el = DamageInput {
            base_stat: 1000.0,
            skill_multiplier: 1.0,
            is_elation_dmg: true,
            elation_val: 0.5,
            elation_extra_val: 0.2,
            elation_point_num: 60.0,
            force_crit: Some(false),
            target_is_broken: true,
            target_base_res: 0.0,
            ..Default::default()
        };
        let bd = calculate_damage(&el);
        let pm = 1.0 + (5.0 * 60.0) / 300.0; // 2.0
        assert!((bd.punchline_mult - pm).abs() < 1e-12);
        assert!((bd.dmg_boost_mult - 1.5 * 2.0 * 1.2).abs() < 1e-12);

        let td = DamageInput {
            base_stat: 1234.5,
            skill_multiplier: 2.0,
            is_true_damage: true,
            ..Default::default()
        };
        let bd_td = calculate_damage(&td);
        assert_eq!(bd_td.final_damage, 2469.0);
        assert_eq!(bd_td.def_mult, 1.0);
    }

    #[test]
    fn test_level_final_damage_added_ratio_multiplier_and_clamp() {
        let base = DamageInput {
            base_stat: 1000.0,
            skill_multiplier: 1.0,
            attacker_level: 80,
            target_level: 80,
            target_is_enemy: true,
            target_base_res: 0.0,
            target_is_broken: true,
            force_crit: Some(false),
            ..Default::default()
        };
        let bd0 = calculate_damage(&base);
        let mut boosted = base.clone();
        boosted.level_final_damage_added_ratio = 0.198;
        let bd1 = calculate_damage(&boosted);
        assert!((bd1.final_damage / bd0.final_damage - 1.198).abs() < 1e-12);

        let mut clamped = base;
        clamped.level_final_damage_added_ratio = -2.0;
        assert_eq!(calculate_damage(&clamped).final_damage, 0.0);
    }
}
