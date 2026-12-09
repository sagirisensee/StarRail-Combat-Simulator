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

    let final_damage = base_dmg
        * crit_mult
        * dmg_boost_mult
        * def_mult
        * res_mult
        * vuln_mult
        * reduction_mult
        * barrier_mult
        * fatigue_mult;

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
}
