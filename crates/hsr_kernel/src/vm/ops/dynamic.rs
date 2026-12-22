#![allow(unused_imports)]
use crate::damage::{calculate_damage, CritMode, DamageBreakdown, DamageInput};
use crate::entity::{Entity, EntityId};
use crate::expr::{dotnet_hash, eval_compiled_expr};
use crate::priority_table::{ActionKind, ActionScheduleCategory, DamageType};
use crate::scheduler::ActionScheduler;
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::executor::{
    resolve_custom_str, AvatarChangeBlueprint, BattleEventBlueprint, BattleEventSkillMeta,
    BattleWorld, CommonSkillDef, DamageEventRecord, ElationSkillSpec, PendingAfterAttack,
    PendingElationEchoAdd, PendingElationStart, PendingElationUnit, PendingInsertAbility,
    PendingInsertAction, ServantBlueprint, SkillPropertyOverride, SummonMonsterBlueprint,
};
use crate::vm::ir::{
    parse_hash_from_value, parse_postfix_expr, CompiledAbilityBundle, DynamicFloatSpec,
};
use crate::vm::modifier_engine::{
    convert_property_pair, element_penetrate_prop, is_max_hp_affecting_prop, AddModifierParams,
    ModifierEngine,
};
use crate::vm::predicates::{
    compare_values, eval_predicate, normalize_element, str_val, PredicateWorld,
};
use crate::vm::target_alias::{
    resolve_target_type, ExecutionContext, TargetEntityView, TargetWorld,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

impl BattleWorld {
    pub fn read_property(&self, entity_name: &str, prop_name: &str) -> f64 {
        if prop_name == "AdditionalBP" {
            return self.entity_boost_points.get(entity_name).copied().unwrap_or(0.0);
        }
        if prop_name == "Shield" && entity_name == "__LIGHT_TEAM__" {
            return self
                .modifier_engine
                .owner_modifier_uids_slice("__LIGHT_TEAM__", None)
                .iter()
                .filter_map(|&uid| {
                    let m = self.modifier_engine.get_modifier(uid)?;
                    if m.destroyed || m.shield_value <= 0.0 {
                        None
                    } else {
                        Some(m.shield_value)
                    }
                })
                .fold(0.0_f64, f64::max);
        }
        let Some(idx) = self.entities.iter().position(|e| e.name == entity_name) else {
            return 0.0;
        };
        match prop_name {
            "Shield" => self.entities[idx].shield,
            "CurrentHP" => self.entities[idx].current_hp,
            "NegativeHP" => self.entities[idx].negative_hp,
            "MaxHP" => self.calculate_entity_stat_ref(entity_name, StatType::MaxHpPercent, false, None),
            "BaseHP" => {
                let e = &self.entities[idx];
                if e.base_white_hp > 0.0 { e.base_white_hp } else { e.base_max_hp }
            }
            "HPRatio" => {
                let max_hp = self.calculate_entity_stat_ref(entity_name, StatType::MaxHpPercent, false, None);
                if max_hp > 0.0 { self.entities[idx].current_hp / max_hp } else { 1.0 }
            }
            "Attack" | "AttackDelta" | "AttackAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::AtkBase, false, None)
            }
            "BaseAttack" => {
                let e = &self.entities[idx];
                if e.base_white_atk > 0.0 { e.base_white_atk } else { e.base_atk }
            }
            "Defence" | "DefenceDelta" | "DefenceAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Def, false, None)
            }
            "BaseDefence" => {
                let e = &self.entities[idx];
                if e.base_white_def > 0.0 { e.base_white_def } else { e.base_def }
            }
            "Speed" => self.calculate_entity_stat_ref(entity_name, StatType::Speed, false, None),
            "BaseSpeed" => {
                let e = &self.entities[idx];
                if e.base_white_speed > 0.0 { e.base_white_speed } else { e.base_speed }
            }
            "CriticalChanceBase" | "CriticalChance" => {
                self.calculate_entity_stat_ref(entity_name, StatType::CritRate, false, None)
            }
            "CriticalDamageBase" | "CriticalDamage" => {
                self.calculate_entity_stat_ref(entity_name, StatType::CritDmg, false, None)
            }
            "AllDamageTypeAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::DmgBoost, false, None)
            }
            "BreakDamageAddedRatioBase" => {
                let mut val = self.calculate_entity_stat_ref(entity_name, StatType::BreakEffect, true, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.as_deref() {
                        val = val.max(self.calculate_entity_stat_ref(master, StatType::BreakEffect, true, None));
                    }
                }
                val
            }
            "BreakDamageAddedRatio" => {
                let mut val = self.calculate_entity_stat_ref(entity_name, StatType::BreakEffect, false, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.as_deref() {
                        val = val.max(self.calculate_entity_stat_ref(master, StatType::BreakEffect, false, None));
                    }
                }
                val
            }
            "HealRatioBase" => self.calculate_entity_stat_ref(entity_name, StatType::OutgoingHealing, false, None),
            "StatusProbabilityBase" | "StatusProbability" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Ehr, false, None)
            }
            "StatusResistanceBase" | "StatusResistance" => {
                self.calculate_entity_stat_ref(entity_name, StatType::EffectRes, false, None)
            }
            "SPRatioBase" => self.calculate_entity_stat_ref(entity_name, StatType::Err, false, None),
            "StanceBreakAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::BreakEfficiency, false, None)
            }
            "Level" => self.entities[idx].level as f64,
            "ElationDamageAddedRatioBase" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Elation, true, None)
            }
            "ElationDamageAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::Elation, false, None)
            }
            "ElationDamageExtraAddedRatio" => {
                self.calculate_entity_stat_ref(entity_name, StatType::ElationExtra, false, None)
            }
            "CurrentSP" | "CurrentSpecialSP" => self.entities[idx].energy,
            "MaxSP" | "MaxSpecialSP" => self.entities[idx].max_energy,
            "CurExtraSpecialSP" => self.entities[idx].extra_special_sp,
            "MaxExtraSpecialSP" => self
                .modifier_engine
                .get_modifier_property_sum(entity_name, "MaxExtraSpecialSP"),
            "SPRatio" => {
                let e = &self.entities[idx];
                if e.max_energy > 0.0 { e.energy / e.max_energy } else { 0.0 }
            }
            "CurrentStance" => {
                let cur_t = self.entities[idx].current_toughness;
                if cur_t <= 0.0 && self.entities[idx].red_stance_active {
                    self.entities[idx].current_red_stance
                } else {
                    cur_t
                }
            }
            "MaxStance" => self.entities[idx].max_toughness,
            "ActionDelay" => {
                let spd = self.calculate_entity_stat_ref(entity_name, StatType::Speed, false, None);
                self.entities[idx].remaining_av(spd) / 10.0
            }
            "RallyHP" => self
                .modifier_engine
                .owner_prop_uids_slice(entity_name)
                .iter()
                .filter_map(|&uid| self.modifier_engine.get_modifier(uid))
                .filter(|m| !m.stats_detached)
                .map(|m| m.properties.get("RallyHP").copied().unwrap_or(0.0))
                .sum(),
            _ => {
                if let Some(base_prop) = convert_property_pair(prop_name) {
                    self.modifier_engine
                        .sum_convert_property(entity_name, prop_name, base_prop)
                } else {
                    self.modifier_engine
                        .get_modifier_property_sum(entity_name, prop_name)
                }
            }
        }
    }

    pub fn read_property_mut(&mut self, entity_name: &str, prop_name: &str) -> f64 {
        if prop_name == "Shield" && entity_name == "__LIGHT_TEAM__" {
            return self
                .modifier_engine
                .owner_modifier_uids_slice("__LIGHT_TEAM__", None)
                .iter()
                .filter_map(|&uid| {
                    let m = self.modifier_engine.get_modifier(uid)?;
                    if m.destroyed || m.shield_value <= 0.0 {
                        None
                    } else {
                        Some(m.shield_value)
                    }
                })
                .fold(0.0_f64, f64::max);
        }
        let Some(idx) = self.entities.iter().position(|e| e.name == entity_name) else {
            return 0.0;
        };
        match prop_name {
            "Shield" => self.entities[idx].shield,
            "CurrentHP" => self.entities[idx].current_hp,
            "NegativeHP" => self.entities[idx].negative_hp,
            "MaxHP" => self.calculate_entity_stat(entity_name, StatType::MaxHpPercent, false, None),
            "BaseHP" => {
                let e = &self.entities[idx];
                if e.base_white_hp > 0.0 { e.base_white_hp } else { e.base_max_hp }
            }
            "HPRatio" => {
                let max_hp =
                    self.calculate_entity_stat(entity_name, StatType::MaxHpPercent, false, None);
                if max_hp > 0.0 {
                    self.entities[idx].current_hp / max_hp
                } else {
                    1.0
                }
            }
            "Attack" | "AttackDelta" | "AttackAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::AtkBase, false, None)
            }
            "BaseAttack" => {
                let e = &self.entities[idx];
                if e.base_white_atk > 0.0 { e.base_white_atk } else { e.base_atk }
            }
            "Defence" | "DefenceDelta" | "DefenceAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::Def, false, None)
            }
            "BaseDefence" => {
                let e = &self.entities[idx];
                if e.base_white_def > 0.0 { e.base_white_def } else { e.base_def }
            }
            "Speed" => self.calculate_entity_stat(entity_name, StatType::Speed, false, None),
            "BaseSpeed" => {
                let e = &self.entities[idx];
                if e.base_white_speed > 0.0 { e.base_white_speed } else { e.base_speed }
            }
            "CriticalChanceBase" | "CriticalChance" => {
                self.calculate_entity_stat(entity_name, StatType::CritRate, false, None)
            }
            "CriticalDamageBase" | "CriticalDamage" => {
                self.calculate_entity_stat(entity_name, StatType::CritDmg, false, None)
            }
            "AllDamageTypeAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::DmgBoost, false, None)
            }
            "BreakDamageAddedRatioBase" => {
                let mut val = self.calculate_entity_stat(entity_name, StatType::BreakEffect, true, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.clone() {
                        val = val.max(self.calculate_entity_stat(&master, StatType::BreakEffect, true, None));
                    }
                }
                val
            }
            "BreakDamageAddedRatio" => {
                let mut val = self.calculate_entity_stat(entity_name, StatType::BreakEffect, false, None);
                if self.entities[idx].is_memosprite {
                    if let Some(master) = self.entities[idx].master_name.clone() {
                        val = val.max(self.calculate_entity_stat(&master, StatType::BreakEffect, false, None));
                    }
                }
                val
            }
            "HealRatioBase" => {
                self.calculate_entity_stat(entity_name, StatType::OutgoingHealing, false, None)
            }
            "StatusProbabilityBase" | "StatusProbability" => {
                self.calculate_entity_stat(entity_name, StatType::Ehr, false, None)
            }
            "StatusResistanceBase" | "StatusResistance" => {
                self.calculate_entity_stat(entity_name, StatType::EffectRes, false, None)
            }
            "SPRatioBase" => {
                self.calculate_entity_stat(entity_name, StatType::Err, false, None)
            }
            "StanceBreakAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::BreakEfficiency, false, None)
            }
            "Level" => self.entities[idx].level as f64,
            "ElationDamageAddedRatioBase" => {
                self.calculate_entity_stat(entity_name, StatType::Elation, true, None)
            }
            "ElationDamageAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::Elation, false, None)
            }
            "ElationDamageExtraAddedRatio" => {
                self.calculate_entity_stat(entity_name, StatType::ElationExtra, false, None)
            }
            "CurrentSP" | "CurrentSpecialSP" => self.entities[idx].energy,
            "MaxSP" | "MaxSpecialSP" => self.entities[idx].max_energy,
            "CurExtraSpecialSP" => self.entities[idx].extra_special_sp,
            "MaxExtraSpecialSP" => self
                .modifier_engine
                .get_modifier_property_sum(entity_name, "MaxExtraSpecialSP"),
            "SPRatio" => {
                let e = &self.entities[idx];
                if e.max_energy > 0.0 { e.energy / e.max_energy } else { 0.0 }
            }
            "CurrentStance" => {
                let cur_t = self.entities[idx].current_toughness;
                if cur_t <= 0.0 && self.entities[idx].red_stance_active {
                    self.entities[idx].current_red_stance
                } else {
                    cur_t
                }
            }
            "MaxStance" => self.entities[idx].max_toughness,
            "ActionDelay" => {
                let spd = self.calculate_entity_stat(entity_name, StatType::Speed, false, None);
                self.entities[idx].remaining_av(spd) / 10.0
            }
            "AdditionalBP" => self.entity_boost_points.get(entity_name).copied().unwrap_or(0.0),
            "RallyHP" => self
                .modifier_engine
                .owner_prop_uids_slice(entity_name)
                .iter()
                .filter_map(|&uid| self.modifier_engine.get_modifier(uid))
                .filter(|m| !m.stats_detached)
                .map(|m| m.properties.get("RallyHP").copied().unwrap_or(0.0))
                .sum(),
            _ => {
                if let Some(base_prop) = convert_property_pair(prop_name) {
                    self.modifier_engine
                        .sum_convert_property(entity_name, prop_name, base_prop)
                } else {
                    self.modifier_engine
                        .get_modifier_property_sum(entity_name, prop_name)
                }
            }
        }
    }

    #[inline]
    pub fn get_equip_dynamic(&self, owner: &str, ability: &str, key_hash: i32) -> Option<f64> {
        let entries = self.equip_dynamics.get(&key_hash)?;
        for (o, a, v) in entries {
            if o == owner && a == ability {
                return Some(*v);
            }
        }
        None
    }

    #[inline]
    pub fn set_equip_dynamic(&mut self, owner: String, ability: String, key_hash: i32, val: f64) {
        let entries = self.equip_dynamics.entry(key_hash).or_default();
        for (o, a, v) in entries.iter_mut() {
            if *o == owner && *a == ability {
                *v = val;
                return;
            }
        }
        entries.push((owner, ability, val));
    }

    pub fn resolve_hash_value(&self, key_hash: i32, ctx: &ExecutionContext) -> f64 {
        if let Some(td) = &ctx.template_dynamics {
            if let Some(&v) = td.get(&key_hash) {
                return v;
            }
        }
        if let Some(&v) = ctx.local_dynamics.get(&key_hash) {
            return v;
        }
        let mut mod_caster: Option<&str> = None;
        let mut mod_ability: Option<&str> = None;
        if let Some(uid) = ctx.modifier_uid {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                if let Some(bv) = m.resolve_bound_value(key_hash) {
                    return bv;
                }
                if let Some(&v) = m.dynamic_values.get(&key_hash) {
                    return v;
                }
                mod_caster = Some(m.caster_id.as_str());
                if !m.ability_name.is_empty() {
                    mod_ability = Some(m.ability_name.as_str());
                }
            }
        }
        let eff_ab = if !ctx.ability_name.is_empty() {
            ctx.ability_name.as_str()
        } else {
            mod_ability.unwrap_or("")
        };
        if !eff_ab.is_empty() {
            if let Some(entries) = self.equip_dynamics.get(&key_hash) {
                let oid_str = ctx.modifier_owner_id.as_deref();
                let cid_str = ctx.caster_id.as_str();
                if let Some(oid) = oid_str {
                    if let Some((_, _, v)) = entries.iter().find(|(o, a, _)| o == oid && a == eff_ab) {
                        return *v;
                    }
                }
                if oid_str != Some(cid_str) {
                    if let Some((_, _, v)) = entries.iter().find(|(o, a, _)| o == cid_str && a == eff_ab) {
                        return *v;
                    }
                }
                if let Some(mc) = mod_caster {
                    if mc != cid_str && oid_str != Some(mc) {
                        if let Some((_, _, v)) = entries.iter().find(|(o, a, _)| o == mc && a == eff_ab) {
                            return *v;
                        }
                    }
                }
                if let Some(master) = self.get_entity(cid_str).and_then(|e| e.master_name.as_deref()) {
                    if let Some((_, _, v)) = entries.iter().find(|(o, a, _)| o == master && a == eff_ab) {
                        return *v;
                    }
                }
            }
        }
        if let Some(entries) = self.entity_dynamics.get_hash_entries(key_hash) {
            let oid_str = ctx.modifier_owner_id.as_deref();
            let cid_str = ctx.caster_id.as_str();
            if entries.len() == 1 {
                let (ref o, v) = entries[0];
                let os = o.as_str();
                if oid_str == Some(os) || os == cid_str || mod_caster == Some(os) || os == "__LEVEL__" {
                    return v;
                }
                if self.get_entity(cid_str).and_then(|e| e.master_name.as_deref()) == Some(os) {
                    return v;
                }
            } else {
                if let Some(oid) = oid_str {
                    if let Some((_, v)) = entries.iter().find(|(o, _)| o == oid) {
                        return *v;
                    }
                }
                if oid_str != Some(cid_str) {
                    if let Some((_, v)) = entries.iter().find(|(o, _)| o == cid_str) {
                        return *v;
                    }
                }
                if let Some(mc) = mod_caster {
                    if mc != cid_str && oid_str != Some(mc) {
                        if let Some((_, v)) = entries.iter().find(|(o, _)| o == mc) {
                            return *v;
                        }
                    }
                }
                if let Some(master) = self.get_entity(cid_str).and_then(|e| e.master_name.as_deref()) {
                    if let Some((_, v)) = entries.iter().find(|(o, _)| o == master) {
                        return *v;
                    }
                }
                if let Some((_, v)) = entries.iter().find(|(o, _)| o == "__LEVEL__") {
                    return *v;
                }
            }
        }
        match key_hash {
            -1411713971 => ctx.change_value,
            -1309888788 => {
                let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                self.entity_views
                    .iter()
                    .find(|v| v.name == oid)
                    .map(|v| v.max_hp)
                    .or_else(|| self.get_entity(oid).map(|e| e.base_max_hp))
                    .unwrap_or(0.0)
            }
            -1000084691 => {
                let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                self.get_entity(oid).map(|e| e.current_hp).unwrap_or(0.0)
            }
            _ => 0.0,
        }
    }

    pub fn eval_dynamic_value(&self, spec: Option<&Value>, ctx: &ExecutionContext, default: f64) -> f64 {
        let Some(v) = spec else {
            return default;
        };
        match v {
            Value::Null => default,
            Value::Number(n) => n.as_f64().unwrap_or(default),
            Value::Bool(b) => if *b { 1.0 } else { 0.0 },
            Value::String(s) => s.parse::<f64>().unwrap_or(default),
            Value::Object(map) => {
                // Single pass over the BTreeMap avoids up to 5 separate tree descents.
                let mut is_dyn = false;
                let mut pe_val: Option<&Value> = None;
                let mut dk_val: Option<&Value> = None;
                let mut fv_val: Option<&Value> = None;
                let mut val_val: Option<&Value> = None;
                for (k, item) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (9, Some(b'I')) if kb == b"IsDynamic" => {
                            is_dyn = item.as_bool().unwrap_or(false)
                        }
                        (11, Some(b'P')) if kb == b"PostfixExpr" => pe_val = Some(item),
                        (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(item),
                        (10, Some(b'F')) if kb == b"FixedValue" => fv_val = Some(item),
                        (5, Some(b'V')) if kb == b"Value" => val_val = Some(item),
                        _ => {}
                    }
                }
                if is_dyn {
                    if let Some(pe_v) = pe_val {
                        let ptr = pe_v as *const Value as usize;
                        if let Some(pe) = self.bundle.postfix_cache.get(&ptr) {
                            return eval_compiled_expr(pe, &mut |h| self.resolve_hash_value(h, ctx))
                                .unwrap_or(default);
                        }
                        if let Ok(pe) = parse_postfix_expr(pe_v) {
                            return eval_compiled_expr(&pe, &mut |h| self.resolve_hash_value(h, ctx))
                                .unwrap_or(default);
                        }
                    }
                    if let Some(dk) = dk_val {
                        if let Some(h) = parse_hash_from_value(dk) {
                            return self.resolve_hash_value(h, ctx);
                        }
                    }
                }
                if let Some(fv) = fv_val {
                    if let Some(f) = fv.as_f64() {
                        return f;
                    }
                }
                if let Some(val) = val_val {
                    if let Some(f) = val.as_f64() {
                        return f;
                    }
                }
                if let Some(pe_v) = pe_val {
                    let ptr = pe_v as *const Value as usize;
                    if let Some(pe) = self.bundle.postfix_cache.get(&ptr) {
                        return eval_compiled_expr(pe, &mut |h| self.resolve_hash_value(h, ctx))
                            .unwrap_or(default);
                    }
                }
                let parsed = DynamicFloatSpec::from_json(v, default);
                parsed.eval(|h| self.resolve_hash_value(h, ctx), default)
            }
            _ => default,
        }
    }


    pub(crate) fn dyn_scope_entities(
        &self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
    ) -> Vec<String> {
        let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
        if scope == "SummonerEntity" {
            let spec = map.get("TargetType");
            let default_spec = serde_json::json!({"Alias": "CasterSummoner"});
            let t = resolve_target_type(self, spec.or(Some(&default_spec)), ctx);
            return if let Some(first) = t.into_iter().next() {
                vec![first]
            } else {
                vec![ctx.caster_id.clone()]
            };
        }
        if scope == "TargetEntity" {
            if let Some(tt_spec) = map.get("TargetType") {
                return resolve_target_type(self, Some(tt_spec), ctx);
            }
            let tid = ctx
                .modifier_owner_id
                .clone()
                .unwrap_or_else(|| ctx.caster_id.clone());
            return vec![tid];
        }
        if let Some(tt_spec) = map.get("TargetType") {
            let t = resolve_target_type(self, Some(tt_spec), ctx);
            if !t.is_empty() {
                return t;
            }
        }
        if scope == "Modifier" {
            let tid = ctx
                .modifier_owner_id
                .clone()
                .unwrap_or_else(|| ctx.caster_id.clone());
            return vec![tid];
        }
        vec![ctx.caster_id.clone()]
    }

    pub(crate) fn write_dynamic_to_target(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
        target_id: &str,
        kh: i32,
        val: f64,
    ) -> Result<(), String> {
        if target_id.is_empty() {
            return Ok(());
        }
        let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
        let mut mod_target: Option<u64> = None;
        if let Some(uid) = ctx.modifier_uid {
            if scope == "Modifier" || scope == "ContextModifier" {
                mod_target = Some(uid);
            } else if !matches!(scope, "ContextCaster" | "SummonerEntity" | "TargetEntity") {
                let belongs_to_mod = self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                    let owner_ok = !map.contains_key("TargetType") || target_id == m.owner_id;
                    if !owner_ok {
                        return false;
                    }
                    m.dynamic_values.contains_key(&kh)
                        || self
                            .bundle
                            .lookup_modifier_with_ref(&m.name, &m.reference_mod_name, &m.ability_name)
                            .is_some_and(|def| def.dynamic_float_keys.contains(&kh))
                });
                if belongs_to_mod {
                    mod_target = Some(uid);
                }
            }
        }
        if (scope == "ContextAbility" || (scope.is_empty() && ctx.local_dynamics.contains_key(&kh)))
            && mod_target.is_none()
        {
            ctx.local_dynamics.insert(kh, val);
        }
        if let Some(uid) = mod_target {
            let old_val = self
                .modifier_engine
                .get_modifier(uid)
                .and_then(|m| m.dynamic_values.get(&kh).copied())
                .unwrap_or(0.0);
            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                m.dynamic_values.insert(kh, val);
            }
            self.check_dynamic_value_changes(None, Some(uid), kh, old_val, val)
        } else {
            let eff_ab = if !ctx.ability_name.is_empty() {
                ctx.ability_name.clone()
            } else if let Some(uid) = ctx.modifier_uid {
                self.modifier_engine
                    .get_modifier(uid)
                    .map(|m| m.ability_name.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if scope == "ContextAbility" && !eff_ab.is_empty() {
                let old_val = self
                    .get_equip_dynamic(target_id, &eff_ab, kh)
                    .or_else(|| self.entity_dynamics.get_str(target_id, kh))
                    .unwrap_or(0.0);
                self.set_equip_dynamic(target_id.to_string(), eff_ab, kh, val);
                return self.check_dynamic_value_changes(Some(target_id), None, kh, old_val, val);
            }
            if !eff_ab.is_empty() {
                if let Some(entries) = self.equip_dynamics.get_mut(&kh) {
                    if let Some((_, _, eq_val)) =
                        entries.iter_mut().find(|(o, a, _)| o == target_id && a == &eff_ab)
                    {
                        if target_id == "__LEVEL__" {
                            let old_val = *eq_val;
                            *eq_val = val;
                            return self.check_dynamic_value_changes(
                                Some(target_id),
                                None,
                                kh,
                                old_val,
                                val,
                            );
                        }
                        *eq_val = val;
                    }
                }
            }
            self.set_entity_dynamic_and_notify(target_id, kh, val)
        }
    }


    pub(crate) fn write_dynamic_scoped(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
        kh: i32,
        val: f64,
    ) -> Result<(), String> {
        let scope = map.get("ContextScope").and_then(Value::as_str).unwrap_or("");
        if scope == "ContextTaskTemplate"
            || (scope.is_empty()
                && ctx
                    .template_dynamics
                    .as_ref()
                    .is_some_and(|td| td.contains_key(&kh)))
        {
            if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                td.insert(kh, val);
            } else {
                ctx.local_dynamics.insert(kh, val);
            }
            return Ok(());
        }
        let targets = self.dyn_scope_entities(map, ctx);
        for tid in targets {
            self.write_dynamic_to_target(map, ctx, &tid, kh, val)?;
        }
        Ok(())
    }


    pub(crate) fn set_entity_dynamic_and_notify(
        &mut self,
        entity_id: &str,
        key_hash: i32,
        new_val: f64,
    ) -> Result<(), String> {
        let old_val = self
            .entity_dynamics
            .insert_str(entity_id, key_hash, new_val)
            .unwrap_or(0.0);
        self.check_dynamic_value_changes(Some(entity_id), None, key_hash, old_val, new_val)
    }

}
