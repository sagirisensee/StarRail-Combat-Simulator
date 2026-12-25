//! Official ConfigAbility Predicate evaluator (Phase 2).
//!
//! 1-to-1 parity with `simulator/vm/ops/predicates.py`:
//! - Exact `_compare_values` (`eps = 1e-6`)
//! - `Inverse` negation wrapper
//! - Boolean combinators (`ByAnd`, `ByAny`, `ByNot`)
//! - Dynamic values, Modifier values/flags/callbacks, Target/Team/Alive/EntityType checks,
//!   Skill/Attack/DamageType/Weakness/SP/HP/Wave/StatusCount predicates

use crate::expr::dotnet_hash;
use crate::vm::target_alias::{resolve_target_type, ExecutionContext, TargetWorld};
use rustc_hash::FxHashSet;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::sync::OnceLock;

pub const COMPARE_EPS: f64 = 1e-6;

#[inline]
fn default_caster_alias() -> &'static Value {
    static V: OnceLock<Value> = OnceLock::new();
    V.get_or_init(|| serde_json::json!({"Alias": "Caster"}))
}

#[inline]
fn default_mod_owner_alias() -> &'static Value {
    static V: OnceLock<Value> = OnceLock::new();
    V.get_or_init(|| serde_json::json!({"Alias": "ModifierOwnerEntity"}))
}

/// Exact parity with `simulator/vm/ops/predicates.py::_compare_values`.
#[inline]
pub fn compare_values(lhs: f64, rhs: f64, cmp_type: &str) -> Result<bool, String> {
    let b = cmp_type.as_bytes();
    match (b.len(), b.first().copied()) {
        (5, Some(b'E')) if b == b"Equal" => Ok((lhs - rhs).abs() <= COMPARE_EPS),
        (8, Some(b'N')) if b == b"NotEqual" => Ok((lhs - rhs).abs() > COMPARE_EPS),
        (7, Some(b'G')) if b == b"Greater" => Ok(lhs > rhs + COMPARE_EPS),
        (12, Some(b'G')) if b == b"GreaterEqual" => Ok(lhs >= rhs - COMPARE_EPS),
        (4, Some(b'L')) if b == b"Less" => Ok(lhs < rhs - COMPARE_EPS),
        (9, Some(b'L')) if b == b"LessEqual" => Ok(lhs <= rhs + COMPARE_EPS),
        _ => Err(format!("Unknown CompareType: {cmp_type}")),
    }
}

#[inline]
fn str_cow<'a>(v: Option<&'a Value>) -> Cow<'a, str> {
    match v {
        None | Some(Value::Null) => Cow::Borrowed(""),
        Some(Value::String(s)) => Cow::Borrowed(s.as_str()),
        Some(Value::Object(m)) => {
            let mut val_s: Option<&str> = None;
            let mut raw_s: Option<&str> = None;
            for (k, item) in m {
                let b = k.as_bytes();
                match (b.len(), b.first().copied()) {
                    (5, Some(b'V')) if b == b"Value" => val_s = item.as_str(),
                    (9, Some(b'R')) if b == b"RawString" => raw_s = item.as_str(),
                    _ => {}
                }
            }
            Cow::Borrowed(val_s.or(raw_s).unwrap_or(""))
        }
        Some(other) => Cow::Owned(other.to_string()),
    }
}

#[inline]
fn hash_from_str_val(v: Option<&Value>) -> i32 {
    match v {
        None | Some(Value::Null) => dotnet_hash(""),
        Some(Value::String(s)) => dotnet_hash(s.as_str()),
        Some(Value::Object(m)) => {
            let mut val_s: Option<&str> = None;
            let mut raw_s: Option<&str> = None;
            for (k, item) in m {
                let b = k.as_bytes();
                match (b.len(), b.first().copied()) {
                    (5, Some(b'V')) if b == b"Value" => val_s = item.as_str(),
                    (9, Some(b'R')) if b == b"RawString" => raw_s = item.as_str(),
                    _ => {}
                }
            }
            dotnet_hash(val_s.or(raw_s).unwrap_or(""))
        }
        Some(other) => dotnet_hash(&other.to_string()),
    }
}

#[inline]
fn eq_enum_colon_pair(s: &str, enum_idx: i64, ev_val: i64) -> bool {
    let Some((lhs, rhs)) = s.split_once(':') else {
        return false;
    };
    lhs.parse::<i64>().ok() == Some(enum_idx) && rhs.parse::<i64>().ok() == Some(ev_val)
}

#[inline]
fn str_slice_contains_eq(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.len() <= 8 && b.len() <= 8 {
        return a.iter().all(|x| b.iter().any(|y| y == x))
            && b.iter().all(|y| a.iter().any(|x| x == y));
    }
    let s1: FxHashSet<&str> = a.iter().map(String::as_str).collect();
    let s2: FxHashSet<&str> = b.iter().map(String::as_str).collect();
    s1 == s2
}

#[inline]
fn str_slice_intersects(a: &[String], b: &[String]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.len() <= 8 || b.len() <= 8 {
        return a.iter().any(|x| b.iter().any(|y| y == x));
    }
    let set: FxHashSet<&str> = a.iter().map(String::as_str).collect();
    b.iter().any(|y| set.contains(y.as_str()))
}

pub fn str_val(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(m)) => m
            .get("Value")
            .or_else(|| m.get("RawString"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(other) => other.to_string(),
    }
}

/// Exact parity with `simulator/vm/ops/predicates.py::_format_dynamic_raw_string`.
pub fn format_dynamic_raw_string(
    world: &dyn PredicateWorld,
    raw_spec: Option<&Value>,
    ctx: &ExecutionContext,
) -> String {
    let raw: Cow<'_, str> = match raw_spec {
        None | Some(Value::Null) => Cow::Borrowed(""),
        Some(Value::Object(m)) => {
            let mut raw_s: Option<&str> = None;
            let mut val_s: Option<&str> = None;
            for (k, item) in m {
                match k.as_str() {
                    "RawString" => raw_s = item.as_str(),
                    "Value" => val_s = item.as_str(),
                    _ => {}
                }
            }
            Cow::Borrowed(raw_s.or(val_s).unwrap_or(""))
        }
        Some(Value::String(s)) => Cow::Borrowed(s.as_str()),
        Some(other) => Cow::Owned(other.to_string()),
    };
    if !raw.contains('{') {
        return raw.into_owned();
    }
    let owner_id = ctx
        .modifier_owner_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&ctx.caster_id);
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw.as_ref();
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let var_name = after_open[..close].trim();
            if let Some(cs) = ctx.custom_strings.get(var_name) {
                out.push_str(cs);
            } else {
                let val = world.get_dynamic_value(owner_id, dotnet_hash(var_name), ctx);
                let rounded = val.round();
                if (val - rounded).abs() < 1e-6 {
                    out.push_str(&(rounded as i64).to_string());
                } else {
                    out.push_str(&format!("{val}"));
                }
            }
            rest = &after_open[close + 1..];
        } else {
            out.push('{');
            rest = after_open;
        }
    }
    out.push_str(rest);
    out
}

#[inline]
pub fn normalize_element(raw: &str) -> &'static str {
    let s = crate::vm::target_alias::fast_trim(raw);
    match s.len() {
        3 => {
            if s.eq_ignore_ascii_case("ice") || s == "冰" {
                "Ice"
            } else if s == "火" {
                "Fire"
            } else if s == "雷" {
                "Lightning"
            } else if s == "风" {
                "Wind"
            } else {
                ""
            }
        }
        4 => {
            if s.eq_ignore_ascii_case("fire") {
                "Fire"
            } else if s.eq_ignore_ascii_case("wind") {
                "Wind"
            } else {
                ""
            }
        }
        6 => {
            if s == "物理" {
                "Physical"
            } else if s == "量子" {
                "Quantum"
            } else if s == "虚数" {
                "Imaginary"
            } else {
                ""
            }
        }
        7 => {
            if s.eq_ignore_ascii_case("quantum") {
                "Quantum"
            } else if s.eq_ignore_ascii_case("thunder") {
                "Lightning"
            } else {
                ""
            }
        }
        8 if s.eq_ignore_ascii_case("physical") => "Physical",
        9 => {
            if s.eq_ignore_ascii_case("lightning") {
                "Lightning"
            } else if s.eq_ignore_ascii_case("imaginary") {
                "Imaginary"
            } else {
                ""
            }
        }
        _ => "",
    }
}

#[inline]
fn elem_bit(raw: &str) -> u8 {
    match normalize_element(raw) {
        "Physical" => 1 << 0,
        "Fire" => 1 << 1,
        "Ice" => 1 << 2,
        "Lightning" => 1 << 3,
        "Wind" => 1 << 4,
        "Quantum" => 1 << 5,
        "Imaginary" => 1 << 6,
        _ => 0,
    }
}

#[inline]
fn norm_skill_type(s: &str) -> &str {
    match s {
        "BPSkill" | "Skill" => "Skill",
        other => other,
    }
}

#[inline]
fn pred_type_str(map: &Map<String, Value>) -> &str {
    // '$' (0x24) sorts before all ASCII letters and '_', so "$type" is almost always
    // the very first entry in the BTreeMap leaf — avoiding a tree search + memcmp call.
    if let Some((k, v)) = map.iter().next() {
        let kb = k.as_bytes();
        if kb.len() == 5 && kb == b"$type" {
            return v.as_str().unwrap_or("");
        }
    }
    map.get("$type").and_then(Value::as_str).unwrap_or("")
}

#[inline]
fn pred_has_inverse_true(pred: &Map<String, Value>) -> bool {
    if pred.len() <= 1 {
        return false;
    }
    if pred.len() <= 4 {
        for (k, v) in pred {
            let b = k.as_bytes();
            if b.len() == 7 && b == b"Inverse" {
                return v.as_bool().unwrap_or(false);
            }
        }
        return false;
    }
    pred.get("Inverse").and_then(Value::as_bool).unwrap_or(false)
}

#[inline]
fn apply_inverse(raw: Result<bool, String>, inverse: bool) -> Result<bool, String> {
    raw.map(|b| if inverse { !b } else { b })
}

#[inline]
fn eval_fixed_num_fast(v: &Value, default: f64) -> Option<f64> {
    match v {
        Value::Number(n) => Some(n.as_f64().unwrap_or(default)),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Null => Some(default),
        Value::Object(m) => {
            let mut fv: Option<&Value> = None;
            let mut val: Option<&Value> = None;
            for (k, item) in m {
                let b = k.as_bytes();
                match (b.len(), b.first().copied()) {
                    (9, Some(b'I')) if b == b"IsDynamic" => {
                        if item.as_bool().unwrap_or(false) {
                            return None;
                        }
                    }
                    (11, Some(b'P')) if b == b"PostfixExpr" => return None,
                    (10, Some(b'D')) if b == b"DynamicKey" => return None,
                    (10, Some(b'F')) if b == b"FixedValue" => fv = Some(item),
                    (5, Some(b'V')) if b == b"Value" => val = Some(item),
                    _ => {}
                }
            }
            if let Some(fv_v) = fv {
                return match fv_v {
                    Value::Number(n) => Some(n.as_f64().unwrap_or(default)),
                    Value::Object(im) => {
                        for (ik, iv) in im {
                            let ib = ik.as_bytes();
                            if ib.len() == 5 && ib == b"Value" {
                                return Some(iv.as_f64().unwrap_or(default));
                            }
                        }
                        None
                    }
                    _ => None,
                };
            }
            if let Some(vv) = val {
                return vv.as_f64();
            }
            None
        }
        _ => None,
    }
}

#[inline]
fn eval_num_fast(
    world: &dyn PredicateWorld,
    spec: Option<&Value>,
    ctx: &ExecutionContext,
    default: f64,
) -> f64 {
    let Some(v) = spec else {
        return default;
    };
    if let Some(f) = eval_fixed_num_fast(v, default) {
        return f;
    }
    world.eval_dynamic_num(v, ctx, default)
}

#[inline]
fn entity_type_mask_bits(want: &str) -> u8 {
    // Bit 0: BattleEvent, Bit 1: Servant, Bit 2: Avatar, Bit 3: Monster
    let b = want.as_bytes();
    match (b.len(), b.first().copied()) {
        (0, _) => 0,
        (6, Some(b'A')) if b == b"Avatar" => 1 << 2,
        (7, Some(b'M')) if b == b"Monster" => 1 << 3,
        (7, Some(b'S')) if b == b"Servant" => 1 << 1,
        (11, Some(b'B')) if b == b"BattleEvent" => 1 << 0,
        _ => {
            let mut m = 0u8;
            if want.contains("BattleEvent") {
                m |= 1 << 0;
            }
            if want.contains("Servant") {
                m |= 1 << 1;
            }
            if want.contains("Avatar") {
                m |= 1 << 2;
            }
            if want.contains("Monster") {
                m |= 1 << 3;
            }
            m
        }
    }
}

#[inline]
fn parse_alive_state_mask(mask: &str, alive_state: Option<&str>) -> (bool, bool) {
    let alive_is_dead = alive_state.is_some_and(|s| s.len() == 4 && s.as_bytes() == b"Dead");
    let mb = mask.as_bytes();
    match (mb.len(), mb.first().copied()) {
        (0, _) => (alive_is_dead, false),
        (3, Some(b'A')) if mb == b"All" => (alive_is_dead, false),
        (5, Some(b'A')) if mb == b"Alive" => (alive_is_dead, false),
        (4, Some(b'D')) if mb == b"Dead" => (true, false),
        (5, Some(b'L')) if mb == b"Limbo" => (alive_is_dead, true),
        (5, Some(b'D')) if mb == b"Dying" => (alive_is_dead, true),
        (9, Some(b'R')) if mb == b"Revivable" => (alive_is_dead, true),
        (10, Some(b'D')) if mb == b"Dead|Limbo" || mb == b"Dead,Limbo" => (true, true),
        (11, Some(b'D')) if mb == b"Dead, Limbo" => (true, true),
        (11, Some(b'A'))
            if mb == b"Alive|Limbo" || mb == b"Alive,Limbo" || mb == b"Alive|Dying" || mb == b"Alive,Dying" =>
        {
            (alive_is_dead, true)
        }
        (12, Some(b'A')) if mb == b"Alive, Limbo" || mb == b"Alive, Dying" => (alive_is_dead, true),
        (13, Some(b'A')) if mb == b"Alive | Limbo" => (alive_is_dead, true),
        _ => (
            mask.contains("Dead") || alive_is_dead,
            mask.contains("Limbo")
                || mask.contains("Revivable")
                || mask.contains("Deathrattle")
                || mask.contains("Dying"),
        ),
    }
}

enum SimpleTarget<'a> {
    None,
    One(&'a str),
    Fallback,
}

#[inline]
fn resolve_simple_alias<'a>(
    world: &'a dyn PredicateWorld,
    alias: &str,
    ctx: &'a ExecutionContext,
    param_override: Option<&'a str>,
) -> SimpleTarget<'a> {
    let a = crate::vm::target_alias::fast_trim(alias);
    if a.is_empty() {
        return SimpleTarget::None;
    }
    if world.resolve_global_target_alias(a).is_some() {
        return SimpleTarget::Fallback;
    }
    let b = a.as_bytes();
    match (b.len(), b.first().copied()) {
        (6, Some(b'C')) if b == b"Caster" => {
            if ctx.caster_id.is_empty() {
                SimpleTarget::None
            } else {
                SimpleTarget::One(ctx.caster_id.as_str())
            }
        }
        (19, Some(b'M')) if b == b"ModifierOwnerEntity" => {
            let eid = ctx
                .modifier_owner_id
                .as_deref()
                .unwrap_or(ctx.caster_id.as_str());
            if eid.is_empty() {
                SimpleTarget::None
            } else {
                SimpleTarget::One(eid)
            }
        }
        (11, Some(b'P')) if b == b"ParamEntity" => {
            match param_override.or(ctx.param_entity_id.as_deref()) {
                Some(eid) => SimpleTarget::One(eid),
                None => SimpleTarget::None,
            }
        }
        (12, Some(b'P')) if b == b"ParamEntity2" => match ctx.param_entity2_id.as_deref() {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        (19, Some(b'A')) if b == b"AbilityTargetEntity" => match ctx.ability_target_ids.as_slice() {
            [one] => SimpleTarget::One(one.as_str()),
            [] if !ctx.caster_id.is_empty() => SimpleTarget::One(ctx.caster_id.as_str()),
            [] => SimpleTarget::None,
            _ => SimpleTarget::Fallback,
        },
        (20, Some(b'I')) if b == b"InherentTargetEntity" => match ctx.ability_target_ids.as_slice() {
            [one] => SimpleTarget::One(one.as_str()),
            [] if !ctx.caster_id.is_empty() => SimpleTarget::One(ctx.caster_id.as_str()),
            [] => SimpleTarget::None,
            _ => SimpleTarget::Fallback,
        },
        (22, Some(b'C')) if b == b"CurrentTurnOwnerEntity" => match world.current_turn_entity() {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        (23, Some(b'C')) if b == b"CurrentTurnActionEntity" => match world
            .current_turn_entity()
            .or_else(|| world.override_turn_action_entity())
        {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        (20, Some(b'D')) if b == b"DamageDefenderEntity" => {
            if let Some(pid) = param_override.or(ctx.param_entity_id.as_deref()) {
                SimpleTarget::One(pid)
            } else if let Some(a) = ctx.attack_target_ids.first() {
                SimpleTarget::One(a.as_str())
            } else if let Some(a) = ctx.ability_target_ids.first() {
                SimpleTarget::One(a.as_str())
            } else {
                SimpleTarget::None
            }
        }
        (20, Some(b'D')) if b == b"DamageAttackerEntity" => {
            if ctx.caster_id.is_empty() {
                SimpleTarget::None
            } else {
                SimpleTarget::One(ctx.caster_id.as_str())
            }
        }
        _ => SimpleTarget::Fallback,
    }
}

#[inline]
fn resolve_simple_target<'a>(
    world: &'a dyn PredicateWorld,
    spec: Option<&Value>,
    ctx: &'a ExecutionContext,
    param_override: Option<&'a str>,
) -> SimpleTarget<'a> {
    match spec {
        None | Some(Value::Null) => {
            if ctx.caster_id.is_empty() {
                SimpleTarget::None
            } else {
                SimpleTarget::One(ctx.caster_id.as_str())
            }
        }
        Some(Value::String(s)) => resolve_simple_alias(world, s.as_str(), ctx, param_override),
        Some(Value::Object(map)) => {
            let mut t: &str = "";
            let mut alias: Option<&str> = None;
            for (k, v) in map {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (5, Some(b'$')) if kb == b"$type" => t = v.as_str().unwrap_or(""),
                    (5, Some(b'A')) if kb == b"Alias" => alias = v.as_str(),
                    _ => {}
                }
            }
            let tb = t.as_bytes();
            let is_alias = (tb.len() == 24 && tb == b"RPG.GameCore.TargetAlias")
                || (tb.is_empty() && alias.is_some());
            if is_alias {
                resolve_simple_alias(world, alias.unwrap_or(""), ctx, param_override)
            } else {
                SimpleTarget::Fallback
            }
        }
        _ => SimpleTarget::Fallback,
    }
}

#[inline]
fn ensure_param_ctx<'a>(
    base_ctx: &ExecutionContext,
    param_override: &str,
    cache: &'a mut Option<ExecutionContext>,
) -> &'a ExecutionContext {
    let slot = cache.get_or_insert_with(|| base_ctx.clone_with_param(None));
    match &mut slot.param_entity_id {
        Some(s) => {
            s.clear();
            s.push_str(param_override);
        }
        None => {
            slot.param_entity_id = Some(param_override.to_string());
        }
    }
    slot
}

#[inline]
fn matches_entity_type(e: &crate::vm::target_alias::TargetEntityView, bits: u8) -> bool {
    if (bits & (1 << 0)) != 0 && e.is_battle_event_entity() {
        return true;
    }
    if (bits & (1 << 1)) != 0 && e.is_memosprite {
        return true;
    }
    if (bits & (1 << 2)) != 0
        && !e.is_enemy
        && !e.is_memosprite
        && !e.is_proxy
        && !e.is_battle_event_entity()
    {
        return true;
    }
    if (bits & (1 << 3)) != 0 && e.is_enemy {
        return true;
    }
    false
}

#[inline]
fn matches_target_team(e: &crate::vm::target_alias::TargetEntityView, want: &str) -> bool {
    if e.is_battle_event_entity() {
        return matches!(want, "TeamNeutral" | "Neutral");
    }
    let wb = want.as_bytes();
    match (wb.len(), wb.first().copied()) {
        (8, Some(b'T')) if wb == b"TeamDark" => e.is_enemy,
        (4, Some(b'D')) if wb == b"Dark" => e.is_enemy,
        (9, Some(b'T')) if wb == b"TeamLight" => !e.is_enemy,
        (5, Some(b'L')) if wb == b"Light" => !e.is_enemy,
        _ => false,
    }
}

#[inline]
fn resolve_mod_name_cow<'a>(
    mod_name_val: Option<&'a Value>,
    ref_mod_val: Option<&'a Value>,
    ctx: &'a ExecutionContext,
) -> Cow<'a, str> {
    if let Some(Value::Object(mobj)) = mod_name_val {
        let mut is_custom = false;
        let mut custom_key = "";
        let mut val_s: Option<&str> = None;
        let mut raw_s: Option<&str> = None;
        for (k, item) in mobj {
            let b = k.as_bytes();
            match (b.len(), b.first().copied()) {
                (6, Some(b'C')) if b == b"Custom" => is_custom = item.as_bool().unwrap_or(false),
                (3, Some(b'K')) if b == b"Key" => custom_key = item.as_str().unwrap_or(""),
                (5, Some(b'V')) if b == b"Value" => val_s = item.as_str(),
                (9, Some(b'R')) if b == b"RawString" => raw_s = item.as_str(),
                _ => {}
            }
        }
        if is_custom {
            if let Some(s) = ctx.custom_strings.get(custom_key).filter(|s| !s.is_empty()) {
                Cow::Borrowed(s.as_str())
            } else {
                str_cow(ref_mod_val)
            }
        } else {
            Cow::Borrowed(val_s.or(raw_s).unwrap_or(""))
        }
    } else {
        str_cow(mod_name_val)
    }
}

/// Extended read-only world interface required by `eval_predicate`.
pub trait PredicateWorld: TargetWorld {
    fn get_dynamic_value(&self, entity_id: &str, key_hash: i32, ctx: &ExecutionContext) -> f64;
    fn has_modifier(&self, owner_id: &str, mod_name: &str, caster_filter: Option<&str>) -> bool;
    fn has_behavior_flag(
        &self,
        owner_id: &str,
        flag: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> bool;
    fn read_modifier_value(
        &self,
        owner_id: &str,
        mod_name: &str,
        value_type: &str,
        ctx_mod_uid: Option<u64>,
    ) -> Option<f64>;
    fn read_modifier_dynamic(&self, mod_uid: u64, key_hash: i32) -> f64;
    fn is_modifier_alive(&self, mod_uid: u64) -> bool;
    fn count_status_by_type(
        &self,
        owner_id: &str,
        status_type: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> usize;
    fn current_sp(&self) -> i32;
    fn current_wave(&self) -> i32 {
        1
    }
    fn has_more_waves(&self) -> bool {
        false
    }
    fn check_skill_usage_limit(&self, _actor_id: &str, _skill_key: &str, _delay_req: i64) -> bool {
        true
    }
    fn in_elation_time(&self) -> bool {
        false
    }
    fn is_rank_activated(&self, entity_id: &str, trigger_hash: i32) -> bool {
        let _ = (entity_id, trigger_hash);
        false
    }
    fn is_rank_activated_from_lineup(&self, _avatar_id: i32, _req_rank: i32) -> bool {
        false
    }
    fn is_skill_point_activated(&self, _caster_id: &str, _point_trigger_key: &str) -> bool {
        true
    }
    fn stage_type(&self) -> &str {
        ""
    }
    fn stage_id(&self) -> i32 {
        0
    }
    fn in_turn_phase1_end(&self) -> bool {
        false
    }
    fn in_insert_action(&self) -> bool {
        false
    }
    fn has_active_battle_event_id(&self, _event_id: i32) -> bool {
        false
    }
    fn eval_random_chance(&self, _ctx: &ExecutionContext, _chance: f64) -> Option<bool> {
        None
    }
    fn has_avatar_or_appended(&self, _avatar_id: u32) -> bool {
        false
    }
    fn check_invasion_target(&self, _entity_id: &str) -> bool {
        false
    }
    fn current_skill_name(&self) -> &str {
        ""
    }
    fn current_skill_actor(&self) -> &str {
        ""
    }
    fn skill_effect_is_damaging(&self, _entity_id: &str, _skill: &str) -> bool {
        false
    }
    fn has_infinite_monster_wave_left(&self) -> bool {
        false
    }
    fn elation_points_for_query(&self, _owner_id: &str, _query_type: Option<&str>) -> f64 {
        0.0
    }
    fn has_target_lock_hp(&self, _entity_id: &str, _lock_key: &str) -> bool {
        false
    }
    fn min_locked_hp_floor(&self, _entity_id: &str) -> f64 {
        0.0
    }
    fn is_action_delay_locked_for(&self, _target_id: &str, _sources: &[String]) -> bool {
        false
    }
    fn turn_primary_action_done(&self) -> bool {
        false
    }
    fn custom_string_for_ctx(&self, _key: &str, _ctx: &ExecutionContext) -> Option<String> {
        None
    }
    fn regard_as_attack_types(&self, _attacker_id: &str, _orig_attack_type: &str) -> Vec<String> {
        Vec::new()
    }
    fn regard_as_skill_types(&self, _actor_id: &str, _orig_skill_type: &str) -> Vec<String> {
        Vec::new()
    }
    fn is_top_action_delay_target(&self, _targets: &[String], _compare_pool: &[String]) -> bool {
        false
    }
    fn has_relation_group(&self, _rel: &str) -> bool {
        false
    }
    fn is_relation_group_member(&self, _rel: &str, _member_type: &str, _targets: &[String]) -> bool {
        false
    }
    fn is_in_character_id_group(&self, _group_name: &str, _avatar_id: i32) -> bool {
        false
    }
    fn is_hit_blocked(&self, _entity_id: &str) -> bool {
        false
    }
    fn unused_ultra_skill_count(&self, _include_insert_action: bool) -> usize {
        0
    }
    fn unused_insert_ability_count(&self) -> usize {
        0
    }
    fn next_unused_insert_action(&self) -> Option<(String, String, Vec<String>)> {
        None
    }
    fn check_insert_action(
        &self,
        _caster_filter: Option<&[String]>,
        _action_type: Option<&str>,
        _custom_tag: Option<&str>,
        _selection: &str,
        _ctx: &ExecutionContext,
    ) -> bool {
        false
    }
    fn turn_owner_has_pending_one_more(&self) -> bool {
        false
    }
    fn is_in_charm_action(&self) -> bool {
        false
    }
    fn is_control_skill_disabled(&self, _entity_id: &str, _control_skill_type: &str) -> bool {
        false
    }
}

#[inline]
fn resolve_compiled_alias<'a>(
    world: &'a dyn PredicateWorld,
    alias: crate::vm::ir::CompiledTargetAlias,
    ctx: &'a ExecutionContext,
    param_override: Option<&'a str>,
) -> SimpleTarget<'a> {
    if world.resolve_global_target_alias(alias.as_str()).is_some() {
        return SimpleTarget::Fallback;
    }
    use crate::vm::ir::CompiledTargetAlias as A;
    match alias {
        A::Caster | A::DamageAttackerEntity => {
            if ctx.caster_id.is_empty() {
                SimpleTarget::None
            } else {
                SimpleTarget::One(ctx.caster_id.as_str())
            }
        }
        A::ModifierOwnerEntity => {
            let eid = ctx
                .modifier_owner_id
                .as_deref()
                .unwrap_or(ctx.caster_id.as_str());
            if eid.is_empty() {
                SimpleTarget::None
            } else {
                SimpleTarget::One(eid)
            }
        }
        A::ParamEntity => match param_override.or(ctx.param_entity_id.as_deref()) {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        A::ParamEntity2 => match ctx.param_entity2_id.as_deref() {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        A::AbilityTargetEntity | A::InherentTargetEntity => {
            match ctx.ability_target_ids.as_slice() {
                [one] => SimpleTarget::One(one.as_str()),
                [] if !ctx.caster_id.is_empty() => SimpleTarget::One(ctx.caster_id.as_str()),
                [] => SimpleTarget::None,
                _ => SimpleTarget::Fallback,
            }
        }
        A::CurrentTurnOwnerEntity => match world.current_turn_entity() {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        A::CurrentTurnActionEntity => match world
            .current_turn_entity()
            .or_else(|| world.override_turn_action_entity())
        {
            Some(eid) => SimpleTarget::One(eid),
            None => SimpleTarget::None,
        },
        A::DamageDefenderEntity => {
            if let Some(pid) = param_override.or(ctx.param_entity_id.as_deref()) {
                SimpleTarget::One(pid)
            } else if let Some(a) = ctx.attack_target_ids.first() {
                SimpleTarget::One(a.as_str())
            } else if let Some(a) = ctx.ability_target_ids.first() {
                SimpleTarget::One(a.as_str())
            } else {
                SimpleTarget::None
            }
        }
    }
}

#[inline]
fn eval_compiled_pred(
    world: &dyn PredicateWorld,
    cp: &crate::vm::ir::CompiledPred,
    ctx: &ExecutionContext,
    param_override: Option<&str>,
) -> Option<bool> {
    use crate::vm::ir::{CompiledPred as CP, TeamMatchKind as TK};
    match cp {
        CP::TargetAliveState {
            target,
            want_dead,
            allow_limbo,
            inverse,
        } => {
            let res = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world.get_entity(tid).is_some_and(|e| {
                    let alive = e.is_alive()
                        || (*allow_limbo && (e.in_deathrattle_limbo || e.vm_limbo_pending));
                    *want_dead != alive
                }),
                SimpleTarget::Fallback => return None,
            };
            Some(if *inverse { !res } else { res })
        }
        CP::TargetTeam {
            target,
            team,
            inverse,
        } => {
            let res = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        false
                    } else {
                        world.get_entity(tid).is_some_and(|e| {
                            if e.is_battle_event_entity() {
                                matches!(team, TK::Neutral)
                            } else {
                                match team {
                                    TK::Light => !e.is_enemy,
                                    TK::Dark => e.is_enemy,
                                    TK::Neutral | TK::None => false,
                                }
                            }
                        })
                    }
                }
                SimpleTarget::Fallback => return None,
            };
            Some(if *inverse { !res } else { res })
        }
        CP::TargetEntityType {
            target,
            bits,
            inverse,
        } => {
            if *bits == 0 {
                return Some(*inverse);
            }
            let res = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world
                    .get_entity(tid)
                    .is_some_and(|e| matches_entity_type(e, *bits)),
                SimpleTarget::Fallback => return None,
            };
            Some(if *inverse { !res } else { res })
        }
        CP::ContainBehaviorFlag {
            target,
            flag,
            inverse,
        } => {
            let res = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world.has_behavior_flag(tid, flag.as_str(), None),
                SimpleTarget::Fallback => return None,
            };
            Some(if *inverse { !res } else { res })
        }
        CP::IsContainModifier {
            target,
            mod_name,
            only_caster_added,
            inverse,
        } => {
            let c_filter = if *only_caster_added {
                Some(ctx.caster_id.as_str())
            } else {
                None
            };
            let res = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world.has_modifier(tid, mod_name.as_str(), c_filter),
                SimpleTarget::Fallback => return None,
            };
            Some(if *inverse { !res } else { res })
        }
        CP::IsDamageType { mask, inverse } => {
            let res = if *mask == 0 {
                false
            } else if let Some(elem) = ctx.damage_meta.as_ref().and_then(|m| m.get("Element")) {
                (*mask & elem_bit(elem)) != 0
            } else {
                false
            };
            Some(if *inverse { !res } else { res })
        }
        CP::CompareDynamicValue {
            target,
            has_target_type,
            key_hash,
            ctx_is_template,
            rhs,
            cmp,
            inverse,
        } => {
            if param_override.is_some() {
                return None;
            }
            let lhs = if *ctx_is_template {
                if let Some(val) = ctx.template_dynamics.as_ref().and_then(|m| m.get(key_hash)) {
                    *val
                } else {
                    match resolve_compiled_alias(world, *target, ctx, None) {
                        SimpleTarget::One(tid) => world.get_dynamic_value(tid, *key_hash, ctx),
                        SimpleTarget::None => {
                            world.get_dynamic_value(ctx.caster_id.as_str(), *key_hash, ctx)
                        }
                        SimpleTarget::Fallback => return None,
                    }
                }
            } else if *has_target_type {
                match resolve_compiled_alias(world, *target, ctx, None) {
                    SimpleTarget::One(tid) => world.get_dynamic_value(tid, *key_hash, ctx),
                    SimpleTarget::None => {
                        world.get_dynamic_value(ctx.caster_id.as_str(), *key_hash, ctx)
                    }
                    SimpleTarget::Fallback => return None,
                }
            } else {
                world.get_dynamic_value(ctx.caster_id.as_str(), *key_hash, ctx)
            };
            let res = cmp.eval(lhs, *rhs);
            Some(if *inverse { !res } else { res })
        }
        CP::AttackType { types, inverse } => {
            let cur = ctx.current_attack_type.as_str();
            let res = if cur.is_empty() || types.is_empty() {
                false
            } else if types.iter().any(|s| s.as_ref() == cur) {
                true
            } else {
                let atk_id = ctx
                    .attack_attacker_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ctx.caster_id.as_str());
                if atk_id.is_empty() {
                    false
                } else {
                    let extra = world.regard_as_attack_types(atk_id, cur);
                    !extra.is_empty()
                        && types
                            .iter()
                            .any(|s| extra.iter().any(|c| c == s.as_ref()))
                }
            };
            Some(if *inverse { !res } else { res })
        }
        CP::CurrentSkillType {
            want_norm,
            check_regard,
            inverse,
        } => {
            let mut res = norm_skill_type(&ctx.current_skill_type) == want_norm.as_ref();
            if !res && *check_regard {
                let actor_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.as_str()
                } else {
                    ctx.modifier_owner_id.as_deref().unwrap_or("")
                };
                if !actor_id.is_empty() {
                    res = world
                        .regard_as_skill_types(actor_id, &ctx.current_skill_type)
                        .iter()
                        .any(|r| norm_skill_type(r) == want_norm.as_ref());
                }
            }
            Some(if *inverse { !res } else { res })
        }
        CP::RankActivated {
            target,
            trigger_hash,
            inverse,
        } => {
            let res = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world.is_rank_activated(tid, *trigger_hash),
                SimpleTarget::Fallback => return None,
            };
            Some(if *inverse { !res } else { res })
        }
        CP::CompareBP { rhs, cmp, inverse } => {
            let res = cmp.eval(world.current_sp() as f64, *rhs);
            Some(if *inverse { !res } else { res })
        }
        CP::CheckModifierCallBackName { mod_name, inverse } => {
            let res = ctx.callback_modifier_name == mod_name.as_ref();
            Some(if *inverse { !res } else { res })
        }
        CP::IsDamageCritical { inverse } => {
            let res = ctx
                .damage_data
                .as_ref()
                .and_then(|d| d.get("IsCrit"))
                .is_some_and(|&v| v > 0.5);
            Some(if *inverse { !res } else { res })
        }
        CP::IsConvertDamage { inverse } => {
            let res = ctx
                .damage_data
                .as_ref()
                .and_then(|d| d.get("IsConvertDamage"))
                .is_some_and(|&v| v > 0.5);
            Some(if *inverse { !res } else { res })
        }
        CP::IsSplitDamage { inverse } => {
            let res = ctx
                .damage_data
                .as_ref()
                .and_then(|d| d.get("IsSplitDamage"))
                .is_some_and(|&v| v > 0.5);
            Some(if *inverse { !res } else { res })
        }
        CP::IsInElationTime { inverse } => {
            let res = world.in_elation_time();
            Some(if *inverse { !res } else { res })
        }
        CP::IsInsertAction { inverse } => {
            let res = matches!(ctx.current_attack_type.as_str(), "Insert" | "Pursued");
            Some(if *inverse { !res } else { res })
        }
        CP::CompareChangeValue {
            rhs,
            cmp,
            index,
            inverse,
        } => {
            let lhs = if *index == 1 {
                ctx.change_value2
            } else {
                ctx.change_value
            };
            let res = cmp.eval(lhs, *rhs);
            Some(if *inverse { !res } else { res })
        }
        CP::CompareAbilityProperty {
            target,
            prop,
            rhs,
            cmp,
            inverse,
        } => {
            let lhs = match resolve_compiled_alias(world, *target, ctx, param_override) {
                SimpleTarget::None => 0.0,
                SimpleTarget::One(tid) => world.entity_property(tid, prop.as_ref()),
                SimpleTarget::Fallback => return None,
            };
            let res = cmp.eval(lhs, *rhs);
            Some(if *inverse { !res } else { res })
        }
        CP::CheckModifierCallBackBehaviorFlag { flag, inverse } => {
            let res = ctx
                .callback_behavior_flags
                .iter()
                .any(|f| f == flag.as_ref());
            Some(if *inverse { !res } else { res })
        }
        CP::CheckModifierCallBackIsSelf { inverse } => {
            let res = if let (Some(cb_u), Some(cur_u)) =
                (ctx.callback_modifier_uid, ctx.modifier_uid)
            {
                cb_u == cur_u
            } else {
                let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                !oid.is_empty()
                    && param_override.or(ctx.param_entity_id.as_deref()) == Some(oid)
            };
            Some(if *inverse { !res } else { res })
        }
        CP::IsCurrentModifierAlive { inverse } => {
            let res = ctx.modifier_uid.is_some_and(|u| world.is_modifier_alive(u));
            Some(if *inverse { !res } else { res })
        }
        CP::TargetListIntersects { t1, t2, inverse } => {
            let res = match (
                resolve_compiled_alias(world, *t1, ctx, param_override),
                resolve_compiled_alias(world, *t2, ctx, param_override),
            ) {
                (SimpleTarget::None, _) | (_, SimpleTarget::None) => false,
                (SimpleTarget::One(a), SimpleTarget::One(b)) => a == b,
                _ => return None,
            };
            Some(if *inverse { !res } else { res })
        }
    }
}

/// Evaluate a pre-compiled `CompiledPredNode` directly with zero pointer-hash lookup.
#[inline]
pub fn eval_compiled_pred_node(
    world: &dyn PredicateWorld,
    node: &crate::vm::ir::CompiledPredNode,
    ctx: &ExecutionContext,
) -> Result<bool, String> {
    let mut cache = None;
    eval_compiled_pred_node_inner(world, node, ctx, None, &mut cache)
}

#[inline]
fn eval_compiled_pred_node_inner(
    world: &dyn PredicateWorld,
    node: &crate::vm::ir::CompiledPredNode,
    ctx: &ExecutionContext,
    param_override: Option<&str>,
    sub_ctx_cache: &mut Option<ExecutionContext>,
) -> Result<bool, String> {
    use crate::vm::ir::CompiledPredNode as N;
    match node {
        N::AlwaysTrue => Ok(true),
        N::And { items, inverse } => {
            let mut res = true;
            for item in items.iter() {
                if !eval_compiled_pred_node_inner(world, item, ctx, param_override, sub_ctx_cache)? {
                    res = false;
                    break;
                }
            }
            Ok(if *inverse { !res } else { res })
        }
        N::Any { items, inverse } => {
            let mut res = false;
            for item in items.iter() {
                if eval_compiled_pred_node_inner(world, item, ctx, param_override, sub_ctx_cache)? {
                    res = true;
                    break;
                }
            }
            Ok(if *inverse { !res } else { res })
        }
        N::Not { inner, inverse } => {
            let res =
                !eval_compiled_pred_node_inner(world, inner, ctx, param_override, sub_ctx_cache)?;
            Ok(if *inverse { !res } else { res })
        }
        N::Leaf { pred, raw } => {
            if let Some(res) = eval_compiled_pred(world, pred, ctx, param_override) {
                Ok(res)
            } else if let Some(map) = raw.as_object() {
                eval_predicate_map_inner(world, map, ctx, param_override, sub_ctx_cache)
            } else {
                Ok(true)
            }
        }
        N::Raw(v) => eval_predicate_inner(world, Some(v), ctx, param_override, sub_ctx_cache),
    }
}

/// Evaluate a ConfigAbility Predicate JSON node with `Inverse` support.
pub fn eval_predicate(
    world: &dyn PredicateWorld,
    pred: Option<&Value>,
    ctx: &ExecutionContext,
) -> Result<bool, String> {
    let Some(val) = pred else {
        return Ok(true);
    };
    let Some(map) = val.as_object() else {
        return Ok(true);
    };
    if map.is_empty() {
        return Ok(true);
    }
    eval_predicate_map(world, map, ctx)
}

#[inline]
fn eval_predicate_inner(
    world: &dyn PredicateWorld,
    pred: Option<&Value>,
    ctx: &ExecutionContext,
    param_override: Option<&str>,
    sub_ctx_cache: &mut Option<ExecutionContext>,
) -> Result<bool, String> {
    let Some(val) = pred else {
        return Ok(true);
    };
    let Some(map) = val.as_object() else {
        return Ok(true);
    };
    if map.is_empty() {
        return Ok(true);
    }
    eval_predicate_map_inner(world, map, ctx, param_override, sub_ctx_cache)
}

#[inline]
fn eval_predicate_map(
    world: &dyn PredicateWorld,
    pred: &Map<String, Value>,
    ctx: &ExecutionContext,
) -> Result<bool, String> {
    let mut cache = None;
    eval_predicate_map_inner(world, pred, ctx, None, &mut cache)
}

fn eval_predicate_map_inner(
    world: &dyn PredicateWorld,
    pred: &Map<String, Value>,
    ctx: &ExecutionContext,
    param_override: Option<&str>,
    sub_ctx_cache: &mut Option<ExecutionContext>,
) -> Result<bool, String> {
    let t = pred_type_str(pred);
    let tb = t.as_bytes();
    let short = if tb.len() > 13 && &tb[..13] == b"RPG.GameCore." {
        &t[13..]
    } else {
        t
    };
    let sb = short.as_bytes();

    match (sb.len(), sb.first().copied()) {
        (5, Some(b'B')) if sb == b"ByAnd" => {
            let mut list: Option<&Vec<Value>> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (13, Some(b'P')) if kb == b"PredicateList" => list = v.as_array(),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let mut res = true;
            if let Some(arr) = list {
                for p in arr {
                    if !eval_predicate_inner(world, Some(p), ctx, param_override, sub_ctx_cache)? {
                        res = false;
                        break;
                    }
                }
            }
            Ok(if inverse { !res } else { res })
        }

        (5, Some(b'B')) if sb == b"ByAny" => {
            let mut list: Option<&Vec<Value>> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (13, Some(b'P')) if kb == b"PredicateList" => list = v.as_array(),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let mut res = false;
            if let Some(arr) = list {
                for p in arr {
                    if eval_predicate_inner(world, Some(p), ctx, param_override, sub_ctx_cache)? {
                        res = true;
                        break;
                    }
                }
            }
            Ok(if inverse { !res } else { res })
        }

        (5, Some(b'B')) if sb == b"ByNot" => {
            let mut sub: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (9, Some(b'P')) if kb == b"Predicate" => sub = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = !eval_predicate_inner(world, sub, ctx, param_override, sub_ctx_cache)?;
            Ok(if inverse { !res } else { res })
        }

        (21, Some(b'B')) if sb == b"ByCompareDynamicValue" => {
            if let Some(pid) = param_override {
                let sub_ctx = ensure_param_ctx(ctx, pid, sub_ctx_cache);
                let mut dummy = None;
                return eval_predicate_map_inner(world, pred, sub_ctx, None, &mut dummy);
            }
            let mut dyn_val: Option<&Value> = None;
            let mut dyn_key: Option<&Value> = None;
            let mut ctx_scope: Option<&str> = None;
            let mut target_type: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'D')) if kb == b"DynamicValue" => dyn_val = Some(v),
                    (10, Some(b'D')) if kb == b"DynamicKey" => dyn_key = Some(v),
                    (12, Some(b'C')) if kb == b"ContextScope" => ctx_scope = v.as_str(),
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let lhs = if let Some(dv) = dyn_val {
                eval_num_fast(world, Some(dv), ctx, 0.0)
            } else {
                let kh = hash_from_str_val(dyn_key);
                if ctx_scope == Some("ContextTaskTemplate") {
                    if let Some(val) = ctx.template_dynamics.as_ref().and_then(|m| m.get(&kh)) {
                        *val
                    } else {
                        match resolve_simple_target(world, target_type, ctx, None) {
                            SimpleTarget::One(tid) => world.get_dynamic_value(tid, kh, ctx),
                            SimpleTarget::None => {
                                world.get_dynamic_value(ctx.caster_id.as_str(), kh, ctx)
                            }
                            SimpleTarget::Fallback => {
                                let resolved = resolve_target_type(world, target_type, ctx);
                                let tid = resolved
                                    .first()
                                    .map(String::as_str)
                                    .unwrap_or(ctx.caster_id.as_str());
                                world.get_dynamic_value(tid, kh, ctx)
                            }
                        }
                    }
                } else if target_type.is_some() {
                    match resolve_simple_target(world, target_type, ctx, None) {
                        SimpleTarget::One(tid) => world.get_dynamic_value(tid, kh, ctx),
                        SimpleTarget::None => {
                            world.get_dynamic_value(ctx.caster_id.as_str(), kh, ctx)
                        }
                        SimpleTarget::Fallback => {
                            let resolved = resolve_target_type(world, target_type, ctx);
                            let tid = resolved
                                .first()
                                .map(String::as_str)
                                .unwrap_or(ctx.caster_id.as_str());
                            world.get_dynamic_value(tid, kh, ctx)
                        }
                    }
                } else {
                    world.get_dynamic_value(ctx.caster_id.as_str(), kh, ctx)
                }
            };
            let rhs = eval_num_fast(world, cmp_val, ctx, 0.0);
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (19, Some(b'B')) if sb == b"ByIsContainModifier" => {
            let mut target_type: Option<&Value> = None;
            let mut mod_name_val: Option<&Value> = None;
            let mut ref_mod_val: Option<&Value> = None;
            let mut caster_filter: Option<&Value> = None;
            let mut only_caster_added = false;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'M')) if kb == b"ModifierName" => mod_name_val = Some(v),
                    (21, Some(b'R')) if kb == b"ReferenceModifierName" => ref_mod_val = Some(v),
                    (12, Some(b'C')) if kb == b"CasterFilter" => caster_filter = Some(v),
                    (20, Some(b'O')) if kb == b"OnlyCheckCasterAdded" => {
                        only_caster_added = v.as_bool().unwrap_or(false)
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let mname = resolve_mod_name_cow(mod_name_val, ref_mod_val, ctx);
            if mname.is_empty() {
                return Ok(inverse);
            }
            if caster_filter.is_none() {
                let c_filter = if only_caster_added {
                    Some(ctx.caster_id.as_str())
                } else {
                    None
                };
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => return Ok(inverse),
                    SimpleTarget::One(tid) => {
                        let res = world.has_modifier(tid, mname.as_ref(), c_filter);
                        return Ok(if inverse { !res } else { res });
                    }
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        let targets = resolve_target_type(world, target_type, eff_ctx);
                        let res = targets
                            .iter()
                            .any(|tid| world.has_modifier(tid, mname.as_ref(), c_filter));
                        return Ok(if inverse { !res } else { res });
                    }
                }
            }
            let eff_ctx = if let Some(pid) = param_override {
                ensure_param_ctx(ctx, pid, sub_ctx_cache)
            } else {
                ctx
            };
            let targets = resolve_target_type(world, target_type, eff_ctx);
            let res = if targets.is_empty() {
                false
            } else {
                let casters = resolve_target_type(world, caster_filter, eff_ctx);
                if casters.is_empty() {
                    false
                } else {
                    targets.iter().any(|tid| {
                        casters
                            .iter()
                            .any(|cid| world.has_modifier(tid, mname.as_ref(), Some(cid.as_str())))
                    })
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (21, Some(b'B')) if sb == b"ByContainBehaviorFlag" => {
            let mut target_type: Option<&Value> = None;
            let mut behavior_flag: Option<&str> = None;
            let mut flag_fallback: Option<&str> = None;
            let mut caster_filter: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'B')) if kb == b"BehaviorFlag" => behavior_flag = v.as_str(),
                    (4, Some(b'F')) if kb == b"Flag" => flag_fallback = v.as_str(),
                    (12, Some(b'C')) if kb == b"CasterFilter" => caster_filter = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let flag = behavior_flag.or(flag_fallback).unwrap_or("");
            if caster_filter.is_none() {
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => return Ok(inverse),
                    SimpleTarget::One(tid) => {
                        let res = world.has_behavior_flag(tid, flag, None);
                        return Ok(if inverse { !res } else { res });
                    }
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        let targets = resolve_target_type(world, target_type, eff_ctx);
                        let res = targets
                            .iter()
                            .any(|tid| world.has_behavior_flag(tid, flag, None));
                        return Ok(if inverse { !res } else { res });
                    }
                }
            }
            let eff_ctx = if let Some(pid) = param_override {
                ensure_param_ctx(ctx, pid, sub_ctx_cache)
            } else {
                ctx
            };
            let targets = resolve_target_type(world, target_type, eff_ctx);
            let res = if targets.is_empty() {
                false
            } else {
                let cf: FxHashSet<String> = resolve_target_type(world, caster_filter, eff_ctx)
                    .into_iter()
                    .collect();
                targets
                    .iter()
                    .any(|tid| world.has_behavior_flag(tid, flag, Some(&cf)))
            };
            Ok(if inverse { !res } else { res })
        }

        (12, Some(b'B')) if sb == b"ByTargetTeam" => {
            let mut target_type: Option<&Value> = None;
            let mut want = "";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (4, Some(b'T')) if kb == b"Team" => want = v.as_str().unwrap_or(""),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        false
                    } else {
                        world
                            .get_entity(tid)
                            .is_some_and(|e| matches_target_team(e, want))
                    }
                }
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .iter()
                        .any(|tid| {
                            !tid.is_empty()
                                && tid != "__LEVEL__"
                                && world
                                    .get_entity(tid)
                                    .is_some_and(|e| matches_target_team(e, want))
                        })
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (18, Some(b'B')) if sb == b"ByTargetEntityType" => {
            let mut target_type: Option<&Value> = None;
            let mut entity_type: Option<&str> = None;
            let mut entity_type_mask: Option<&str> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (10, Some(b'E')) if kb == b"EntityType" => entity_type = v.as_str(),
                    (14, Some(b'E')) if kb == b"EntityTypeMask" => entity_type_mask = v.as_str(),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let bits = entity_type_mask_bits(entity_type.or(entity_type_mask).unwrap_or(""));
            if bits == 0 {
                return Ok(inverse);
            }
            let res = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world
                    .get_entity(tid)
                    .is_some_and(|e| matches_entity_type(e, bits)),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .iter()
                        .any(|tid| {
                            world
                                .get_entity(tid)
                                .is_some_and(|e| matches_entity_type(e, bits))
                        })
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (18, Some(b'B')) if sb == b"ByTargetAliveState" => {
            let mut target_type: Option<&Value> = None;
            let mut mask = "";
            let mut alive_state: Option<&str> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (14, Some(b'A')) if kb == b"AliveStateMask" => mask = v.as_str().unwrap_or(""),
                    (10, Some(b'A')) if kb == b"AliveState" => alive_state = v.as_str(),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let (want_dead, allow_limbo) = parse_alive_state_mask(mask, alive_state);
            let check = |tid: &str| {
                world.get_entity(tid).is_some_and(|e| {
                    let alive = e.is_alive()
                        || (allow_limbo && (e.in_deathrattle_limbo || e.vm_limbo_pending));
                    want_dead != alive
                })
            };
            let res = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => check(tid),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .iter()
                        .any(|tid| check(tid))
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (14, Some(b'B')) if sb == b"ByIsDamageType" => {
            let mut list: Option<&Vec<Value>> = None;
            let mut dmg_type: Option<&Value> = None;
            let mut target_type: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (14, Some(b'D')) if kb == b"DamageTypeList" => list = v.as_array(),
                    (10, Some(b'D')) if kb == b"DamageType" => dmg_type = Some(v),
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let mut mask: u8 = 0;
            if let Some(arr) = list {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        mask |= elem_bit(s);
                    }
                }
            }
            if mask == 0 {
                if let Some(dt) = dmg_type {
                    let s = dt
                        .as_str()
                        .or_else(|| {
                            dt.as_object().and_then(|om| {
                                for (dk, dv) in om {
                                    let db = dk.as_bytes();
                                    if db.len() == 10 && db == b"DamageType" {
                                        return dv.as_str();
                                    }
                                }
                                None
                            })
                        })
                        .unwrap_or("");
                    mask = elem_bit(s);
                }
            }
            let res = if mask == 0 {
                false
            } else if let Some(elem) = ctx.damage_meta.as_ref().and_then(|m| m.get("Element")) {
                (mask & elem_bit(elem)) != 0
            } else if target_type.is_some() {
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => false,
                    SimpleTarget::One(tid) => world
                        .get_entity(tid)
                        .is_some_and(|e| (mask & elem_bit(&e.element)) != 0),
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        resolve_target_type(world, target_type, eff_ctx)
                            .iter()
                            .any(|tid| {
                                world
                                    .get_entity(tid)
                                    .is_some_and(|e| (mask & elem_bit(&e.element)) != 0)
                            })
                    }
                }
            } else {
                false
            };
            Ok(if inverse { !res } else { res })
        }

        (12, Some(b'B')) if sb == b"ByAttackType" => {
            let mut attack_types: Option<&Vec<Value>> = None;
            let mut single_type = "";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (11, Some(b'A')) if kb == b"AttackTypes" => attack_types = v.as_array(),
                    (10, Some(b'A')) if kb == b"AttackType" => {
                        single_type = v.as_str().unwrap_or("")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let cur = ctx.current_attack_type.as_str();
            let res = if cur.is_empty() {
                false
            } else if let Some(list) = attack_types {
                if list.iter().filter_map(Value::as_str).any(|s| s == cur) {
                    true
                } else {
                    let atk_id = ctx
                        .attack_attacker_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(ctx.caster_id.as_str());
                    if atk_id.is_empty() {
                        false
                    } else {
                        let extra = world.regard_as_attack_types(atk_id, cur);
                        !extra.is_empty()
                            && list
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|s| extra.iter().any(|c| c == s))
                    }
                }
            } else if single_type.is_empty() {
                false
            } else if cur == single_type {
                true
            } else {
                let atk_id = ctx
                    .attack_attacker_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ctx.caster_id.as_str());
                if atk_id.is_empty() {
                    false
                } else {
                    world
                        .regard_as_attack_types(atk_id, cur)
                        .iter()
                        .any(|c| c == single_type)
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (18, Some(b'B')) if sb == b"ByCurrentSkillType" => {
            let mut want = "Normal";
            let mut inverse = false;
            let mut check_regard = true;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (9, Some(b'S')) if kb == b"SkillType" => {
                        want = v.as_str().unwrap_or("Normal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    (22, Some(b'C')) if kb == b"CheckRegardAsSkillType" => {
                        check_regard = v.as_bool().unwrap_or(true)
                    }
                    _ => {}
                }
            }
            let cur_norm = norm_skill_type(&ctx.current_skill_type);
            let want_norm = norm_skill_type(want);
            let mut res = cur_norm == want_norm;
            if !res && check_regard {
                let actor_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.as_str()
                } else {
                    ctx.modifier_owner_id.as_deref().unwrap_or("")
                };
                if !actor_id.is_empty() {
                    res = world
                        .regard_as_skill_types(actor_id, &ctx.current_skill_type)
                        .iter()
                        .any(|r| norm_skill_type(r) == want_norm);
                }
            }
            Ok(if inverse { !res } else { res })
        }

        (22, Some(b'B')) if sb == b"ByCompareModifierValue" => {
            let mut mod_name: Option<&Value> = None;
            let mut vtype = "Layer";
            let mut target_type: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'M')) if kb == b"ModifierName" => mod_name = Some(v),
                    (9, Some(b'V')) if kb == b"ValueType" => vtype = v.as_str().unwrap_or("Layer"),
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let mname = str_cow(mod_name);
            let mut found = None;
            if target_type.is_some() {
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => {}
                    SimpleTarget::One(sid) => {
                        found =
                            world.read_modifier_value(sid, mname.as_ref(), vtype, ctx.modifier_uid);
                    }
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        for sid in resolve_target_type(world, target_type, eff_ctx) {
                            if let Some(v) = world.read_modifier_value(
                                &sid,
                                mname.as_ref(),
                                vtype,
                                ctx.modifier_uid,
                            ) {
                                found = Some(v);
                                break;
                            }
                        }
                    }
                }
            } else {
                found = world.read_modifier_value(
                    ctx.caster_id.as_str(),
                    mname.as_ref(),
                    vtype,
                    ctx.modifier_uid,
                );
                if found.is_none() {
                    if let Some(oid) = ctx.modifier_owner_id.as_deref() {
                        found = world.read_modifier_value(
                            oid,
                            mname.as_ref(),
                            vtype,
                            ctx.modifier_uid,
                        );
                    }
                }
            }
            let Some(lhs) = found else {
                return Ok(inverse);
            };
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (36, Some(b'B')) if sb == b"ByCheckModifierCallBackModifierValue" => {
            let mut vtype = "Layer";
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (9, Some(b'V')) if kb == b"ValueType" => vtype = v.as_str().unwrap_or("Layer"),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let Some(uid) = ctx.callback_modifier_uid.or(ctx.modifier_uid) else {
                return Ok(inverse);
            };
            let Some(lhs) = world.read_modifier_value("", "", vtype, Some(uid)) else {
                return Ok(inverse);
            };
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (19, Some(b'B')) if sb == b"ByCompareParamValue" => {
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(ctx.change_value, rhs, cmp_type), inverse)
        }

        (20, Some(b'B')) if sb == b"ByCompareChangeValue" => {
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut cv_idx: u64 = 0;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (16, Some(b'C')) if kb == b"ChangeValueIndex" => {
                        cv_idx = v.as_u64().unwrap_or(0)
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            let lhs = if cv_idx == 1 {
                ctx.change_value2
            } else {
                ctx.change_value
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (24, Some(b'B')) if sb == b"ByCompareAbilityProperty" => {
            let mut target_type: Option<&Value> = None;
            let mut prop = "";
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (8, Some(b'P')) if kb == b"Property" => prop = v.as_str().unwrap_or(""),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let lhs = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => 0.0,
                SimpleTarget::One(tid) => world.entity_property(tid, prop),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .first()
                        .map(|tid| world.entity_property(tid, prop))
                        .unwrap_or(0.0)
                }
            };
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (16, Some(b'B')) if sb == b"ByCompareHPRatio" => {
            let mut target_type: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let lhs = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => 0.0,
                SimpleTarget::One(tid) => world.entity_property(tid, "HPRatio"),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .first()
                        .map(|tid| world.entity_property(tid, "HPRatio"))
                        .unwrap_or(0.0)
                }
            };
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (11, Some(b'B')) if sb == b"ByCompareHP" => {
            let mut target_type: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            let mut res = false;
            if target_type.is_some() {
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => {}
                    SimpleTarget::One(tid) => {
                        if let Some(e) = world.get_entity(tid) {
                            res = compare_values(e.current_hp, rhs, cmp_type)?;
                        }
                    }
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        for tid in resolve_target_type(world, target_type, eff_ctx) {
                            if let Some(e) = world.get_entity(&tid) {
                                if compare_values(e.current_hp, rhs, cmp_type)? {
                                    res = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                let tid = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(ctx.caster_id.as_str());
                if let Some(e) = world.get_entity(tid) {
                    res = compare_values(e.current_hp, rhs, cmp_type)?;
                }
            }
            Ok(if inverse { !res } else { res })
        }

        (16, Some(b'B')) | (23, Some(b'B'))
            if sb == b"ByCompareSPRatio" || sb == b"ByCompareSpecialSPRatio" =>
        {
            let mut target_type: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let lhs = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => 0.0,
                SimpleTarget::One(tid) => world.entity_property(tid, "SPRatio"),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .first()
                        .map(|tid| world.entity_property(tid, "SPRatio"))
                        .unwrap_or(0.0)
                }
            };
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (11, Some(b'B')) if sb == b"ByCompareBP" => {
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(world.current_sp() as f64, rhs, cmp_type), inverse)
        }

        (15, Some(b'B')) if sb == b"ByRankActivated" => {
            let mut target_type: Option<&Value> = None;
            let mut trigger_key: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" && !v.is_null() => {
                        target_type = Some(v)
                    }
                    (10, Some(b'T')) if kb == b"TriggerKey" => trigger_key = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let t_spec = match target_type {
                Some(v) => v,
                None => default_caster_alias(),
            };
            let th = trigger_key
                .and_then(|v| {
                    v.as_object().and_then(|om| {
                        for (ok, ov) in om {
                            let ob = ok.as_bytes();
                            if ob.len() == 4 && ob == b"Hash" {
                                return ov.as_i64();
                            }
                        }
                        None
                    })
                })
                .unwrap_or(0) as i32;
            let res = match resolve_simple_target(world, Some(t_spec), ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => world.is_rank_activated(tid, th),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, Some(t_spec), eff_ctx)
                        .iter()
                        .any(|tid| world.is_rank_activated(tid, th))
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (27, Some(b'B')) if sb == b"ByCheckModifierCallBackName" => {
            let mut mod_name: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'M')) if kb == b"ModifierName" => mod_name = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = ctx.callback_modifier_name == str_cow(mod_name).as_ref();
            Ok(if inverse { !res } else { res })
        }

        (35, Some(b'B')) if sb == b"ByCheckModifierCallBackBehaviorFlag" => {
            let mut behavior_flag: Option<&str> = None;
            let mut flag_fallback: Option<&str> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (12, Some(b'B')) if kb == b"BehaviorFlag" => behavior_flag = v.as_str(),
                    (4, Some(b'F')) if kb == b"Flag" => flag_fallback = v.as_str(),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let want = behavior_flag.or(flag_fallback).unwrap_or("");
            let res = ctx.callback_behavior_flags.iter().any(|f| f == want);
            Ok(if inverse { !res } else { res })
        }

        (33, Some(b'B')) | (34, Some(b'B'))
            if sb == b"ByCheckModifierCallBackStatusType"
                || sb == b"ByCompareCurrentModifierStatusType" =>
        {
            let mut want = "";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (16, Some(b'T')) if kb == b"TargetStatusType" => {
                        want = v.as_str().unwrap_or("")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = !want.is_empty() && ctx.callback_status_type == want;
            Ok(if inverse { !res } else { res })
        }

        (37, Some(b'B')) if sb == b"ByCompareModifierCallBackDynamicValue" => {
            let mut dyn_key: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'D')) if kb == b"DynamicKey" => dyn_key = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let Some(uid) = ctx.callback_modifier_uid.or(ctx.modifier_uid) else {
                return Ok(inverse);
            };
            let kh = hash_from_str_val(dyn_key);
            let lhs = world.read_modifier_dynamic(uid, kh);
            let rhs = match cmp_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        (29, Some(b'B')) if sb == b"ByCheckModifierCallBackIsSelf" => {
            let inverse = pred_has_inverse_true(pred);
            let res = if let (Some(cb_u), Some(cur_u)) = (ctx.callback_modifier_uid, ctx.modifier_uid)
            {
                cb_u == cur_u
            } else {
                let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
                !oid.is_empty() && param_override.or(ctx.param_entity_id.as_deref()) == Some(oid)
            };
            Ok(if inverse { !res } else { res })
        }

        (24, Some(b'B')) if sb == b"ByIsCurrentModifierAlive" => {
            let inverse = pred_has_inverse_true(pred);
            let res = ctx.modifier_uid.is_some_and(|u| world.is_modifier_alive(u));
            Ok(if inverse { !res } else { res })
        }

        (20, Some(b'B')) | (30, Some(b'B'))
            if sb == b"ByCompareTargetCount" || sb == b"ByCompareTargetCountClientOnly" =>
        {
            if let Some(pid) = param_override {
                let sub_ctx = ensure_param_ctx(ctx, pid, sub_ctx_cache);
                let mut dummy = None;
                return eval_predicate_map_inner(world, pred, sub_ctx, None, &mut dummy);
            }
            let mut target_type: Option<&Value> = None;
            let mut alive_only = false;
            let mut num_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (9, Some(b'A')) if kb == b"AliveOnly" => {
                        alive_only = v.as_bool().unwrap_or(false)
                    }
                    (6, Some(b'N')) if kb == b"Number" => num_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let targets = resolve_target_type(world, target_type, ctx);
            let cnt = if alive_only {
                targets
                    .iter()
                    .filter(|tid| {
                        tid.as_str() == "__LEVEL__"
                            || world
                                .get_entity(tid)
                                .is_some_and(|e| e.is_alive() && !e.in_deathrattle_limbo)
                    })
                    .count()
            } else {
                targets.len()
            };
            let rhs = eval_num_fast(world, num_val, ctx, 0.0);
            apply_inverse(compare_values(cnt as f64, rhs, cmp_type), inverse)
        }

        (24, Some(b'B')) if sb == b"ByCompareCharacterNumber" => {
            if let Some(pid) = param_override {
                let sub_ctx = ensure_param_ctx(ctx, pid, sub_ctx_cache);
                let mut dummy = None;
                return eval_predicate_map_inner(world, pred, sub_ctx, None, &mut dummy);
            }
            let mut target_type: Option<&Value> = None;
            let mut alive_only = true;
            let mut sub_pred: Option<&Value> = None;
            let mut cmp_number: Option<&Value> = None;
            let mut number: Option<&Value> = None;
            let mut cmp_value: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (9, Some(b'A')) if kb == b"AliveOnly" => {
                        alive_only = v.as_bool().unwrap_or(true)
                    }
                    (9, Some(b'P')) if kb == b"Predicate" => sub_pred = Some(v),
                    (13, Some(b'C')) if kb == b"CompareNumber" => cmp_number = Some(v),
                    (6, Some(b'N')) if kb == b"Number" => number = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_value = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("Equal")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let targets = resolve_target_type(world, target_type, ctx);
            let mut cnt: usize = 0;
            let mut inner_cache: Option<ExecutionContext> = None;
            for tid in &targets {
                if alive_only
                    && tid != "__LEVEL__"
                    && !world
                        .get_entity(tid)
                        .is_some_and(|e| e.is_alive() && !e.in_deathrattle_limbo)
                {
                    continue;
                }
                if let Some(sub_p) = sub_pred {
                    if !eval_predicate_inner(
                        world,
                        Some(sub_p),
                        ctx,
                        Some(tid.as_str()),
                        &mut inner_cache,
                    )? {
                        continue;
                    }
                }
                cnt += 1;
            }
            let rhs = eval_num_fast(world, cmp_number.or(number).or(cmp_value), ctx, 0.0);
            apply_inverse(compare_values(cnt as f64, rhs, cmp_type), inverse)
        }

        (12, Some(b'B')) if sb == b"ByIsTeammate" => {
            let mut target_type: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            let res = world.get_entity(oid).is_some_and(|oent| {
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => false,
                    SimpleTarget::One(tid) => {
                        tid != "__LEVEL__"
                            && world
                                .get_entity(tid)
                                .is_some_and(|e| e.is_enemy == oent.is_enemy)
                    }
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        resolve_target_type(world, target_type, eff_ctx)
                            .iter()
                            .any(|tid| {
                                tid != "__LEVEL__"
                                    && world
                                        .get_entity(tid)
                                        .is_some_and(|e| e.is_enemy == oent.is_enemy)
                            })
                    }
                }
            });
            Ok(if inverse { !res } else { res })
        }

        (15, Some(b'B')) if sb == b"ByIsTargetValid" => {
            let mut target_type: Option<&Value> = None;
            let mut alive_only = false;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (9, Some(b'A')) if kb == b"AliveOnly" => {
                        alive_only = v.as_bool().unwrap_or(false)
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => {
                    if alive_only {
                        let inc = world.include_limbo() || world.include_phase_limbo();
                        tid == "__LEVEL__"
                            || world.get_entity(tid).is_some_and(|e| {
                                e.is_alive()
                                    || (inc && (e.in_deathrattle_limbo || e.vm_limbo_pending))
                            })
                    } else {
                        true
                    }
                }
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    let targets = resolve_target_type(world, target_type, eff_ctx);
                    if alive_only {
                        let inc = world.include_limbo() || world.include_phase_limbo();
                        targets.iter().any(|tid| {
                            tid == "__LEVEL__"
                                || world.get_entity(tid).is_some_and(|e| {
                                    e.is_alive()
                                        || (inc && (e.in_deathrattle_limbo || e.vm_limbo_pending))
                                })
                        })
                    } else {
                        !targets.is_empty()
                    }
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (19, Some(b'B')) | (20, Some(b'B'))
            if sb == b"ByIsTurnOwnerEntity" || sb == b"ByIsTurnActionEntity" =>
        {
            let mut target_type: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let Some(cur) = world.current_turn_entity() else {
                return Ok(inverse);
            };
            let res = if target_type.is_some() {
                match resolve_simple_target(world, target_type, ctx, param_override) {
                    SimpleTarget::None => false,
                    SimpleTarget::One(tid) => tid == cur,
                    SimpleTarget::Fallback => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        resolve_target_type(world, target_type, eff_ctx)
                            .iter()
                            .any(|t| t == cur)
                    }
                }
            } else {
                let tid = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(ctx.caster_id.as_str());
                tid == cur
            };
            Ok(if inverse { !res } else { res })
        }

        (18, Some(b'B')) if sb == b"ByIsDamageCritical" => {
            let inverse = pred_has_inverse_true(pred);
            let res = ctx
                .damage_data
                .as_ref()
                .and_then(|d| d.get("IsCrit"))
                .is_some_and(|&v| v > 0.5);
            Ok(if inverse { !res } else { res })
        }

        (17, Some(b'B')) if sb == b"ByIsConvertDamage" => {
            let inverse = pred_has_inverse_true(pred);
            let res = ctx
                .damage_data
                .as_ref()
                .and_then(|d| d.get("IsConvertDamage"))
                .is_some_and(|&v| v > 0.5);
            Ok(if inverse { !res } else { res })
        }

        (15, Some(b'B')) if sb == b"ByIsSplitDamage" => {
            let inverse = pred_has_inverse_true(pred);
            let res = ctx
                .damage_data
                .as_ref()
                .and_then(|d| d.get("IsSplitDamage"))
                .is_some_and(|&v| v > 0.5);
            Ok(if inverse { !res } else { res })
        }

        (17, Some(b'B')) if sb == b"ByIsInElationTime" => {
            let inverse = pred_has_inverse_true(pred);
            let res = world.in_elation_time();
            Ok(if inverse { !res } else { res })
        }

        (16, Some(b'B')) if sb == b"ByIsInsertAction" => {
            let inverse = pred_has_inverse_true(pred);
            let res = matches!(ctx.current_attack_type.as_str(), "Insert" | "Pursued");
            Ok(if inverse { !res } else { res })
        }

        (15, Some(b'B')) if sb == b"ByTargetListAny" => {
            if let Some(pid) = param_override {
                let sub_ctx = ensure_param_ctx(ctx, pid, sub_ctx_cache);
                let mut dummy = None;
                return eval_predicate_map_inner(world, pred, sub_ctx, None, &mut dummy);
            }
            let mut target_type: Option<&Value> = None;
            let mut sub_pred: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (9, Some(b'P')) if kb == b"Predicate" => sub_pred = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let targets = resolve_target_type(world, target_type, ctx);
            let mut res = false;
            let mut inner_cache: Option<ExecutionContext> = None;
            for tid in &targets {
                if eval_predicate_inner(world, sub_pred, ctx, Some(tid.as_str()), &mut inner_cache)?
                {
                    res = true;
                    break;
                }
            }
            Ok(if inverse { !res } else { res })
        }

        (15, Some(b'B')) if sb == b"ByTargetListAll" => {
            if let Some(pid) = param_override {
                let sub_ctx = ensure_param_ctx(ctx, pid, sub_ctx_cache);
                let mut dummy = None;
                return eval_predicate_map_inner(world, pred, sub_ctx, None, &mut dummy);
            }
            let mut target_type: Option<&Value> = None;
            let mut sub_pred: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (9, Some(b'P')) if kb == b"Predicate" => sub_pred = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let targets = resolve_target_type(world, target_type, ctx);
            let mut res = !targets.is_empty();
            if res {
                let mut inner_cache: Option<ExecutionContext> = None;
                for tid in &targets {
                    if !eval_predicate_inner(
                        world,
                        sub_pred,
                        ctx,
                        Some(tid.as_str()),
                        &mut inner_cache,
                    )? {
                        res = false;
                        break;
                    }
                }
            }
            Ok(if inverse { !res } else { res })
        }

        (15, Some(b'B')) if sb == b"ByCompareTarget" => {
            let mut t1_spec: Option<&Value> = None;
            let mut t2_spec: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => t1_spec = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => t2_spec = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = match (
                resolve_simple_target(world, t1_spec, ctx, param_override),
                resolve_simple_target(world, t2_spec, ctx, param_override),
            ) {
                (SimpleTarget::None, _) | (_, SimpleTarget::None) => false,
                (SimpleTarget::One(a), SimpleTarget::One(b)) => a == b,
                _ => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    let t1 = resolve_target_type(world, t1_spec, eff_ctx);
                    if t1.is_empty() {
                        false
                    } else {
                        let t2 = resolve_target_type(world, t2_spec, eff_ctx);
                        str_slice_contains_eq(&t1, &t2)
                    }
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (22, Some(b'B')) if sb == b"ByTargetListIntersects" => {
            let mut t1_spec: Option<&Value> = None;
            let mut t2_spec: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (15, Some(b'F')) if kb == b"FirstTargetType" => t1_spec = Some(v),
                    (16, Some(b'S')) if kb == b"SecondTargetType" => t2_spec = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let res = match (
                resolve_simple_target(world, t1_spec, ctx, param_override),
                resolve_simple_target(world, t2_spec, ctx, param_override),
            ) {
                (SimpleTarget::None, _) | (_, SimpleTarget::None) => false,
                (SimpleTarget::One(a), SimpleTarget::One(b)) => a == b,
                _ => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    let t1 = resolve_target_type(world, t1_spec, eff_ctx);
                    if t1.is_empty() {
                        false
                    } else {
                        let t2 = resolve_target_type(world, t2_spec, eff_ctx);
                        str_slice_intersects(&t1, &t2)
                    }
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (13, Some(b'B')) if sb == b"ByStatusCount" => {
            if let Some(pid) = param_override {
                let sub_ctx = ensure_param_ctx(ctx, pid, sub_ctx_cache);
                let mut dummy = None;
                return eval_predicate_map_inner(world, pred, sub_ctx, None, &mut dummy);
            }
            let mut target_type: Option<&Value> = None;
            let mut want_st = "Debuff";
            let mut caster_filter: Option<&Value> = None;
            let mut cmp_val: Option<&Value> = None;
            let mut cmp_type = "GreaterEqual";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (10, Some(b'S')) if kb == b"StatusType" => {
                        want_st = v.as_str().unwrap_or("Debuff")
                    }
                    (12, Some(b'C')) if kb == b"CasterFilter" => caster_filter = Some(v),
                    (12, Some(b'C')) if kb == b"CompareValue" => cmp_val = Some(v),
                    (11, Some(b'C')) if kb == b"CompareType" => {
                        cmp_type = v.as_str().unwrap_or("GreaterEqual")
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let cf: Option<FxHashSet<String>> = caster_filter.map(|spec| {
                resolve_target_type(world, Some(spec), ctx)
                    .into_iter()
                    .collect()
            });
            let cnt: usize = match resolve_simple_target(world, target_type, ctx, None) {
                SimpleTarget::None => 0,
                SimpleTarget::One(tid) => world.count_status_by_type(tid, want_st, cf.as_ref()),
                SimpleTarget::Fallback => resolve_target_type(world, target_type, ctx)
                    .iter()
                    .map(|tid| world.count_status_by_type(tid, want_st, cf.as_ref()))
                    .sum(),
            };
            let rhs = eval_num_fast(world, cmp_val, ctx, 0.0);
            apply_inverse(compare_values(cnt as f64, rhs, cmp_type), inverse)
        }

        (15, Some(b'B')) if sb == b"ByHasStanceWeak" => {
            let mut target_type: Option<&Value> = None;
            let mut weak_type: Option<&Value> = None;
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (10, Some(b'T')) if kb == b"TargetType" => target_type = Some(v),
                    (8, Some(b'W')) if kb == b"WeakType" => weak_type = Some(v),
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let elem: &'static str = match weak_type {
                Some(Value::Object(m)) => {
                    let mut source_type: Option<&str> = None;
                    let mut read_tt: Option<&Value> = None;
                    let mut dmg_type: Option<&str> = None;
                    for (mk, mv) in m {
                        let mb = mk.as_bytes();
                        match (mb.len(), mb.first().copied()) {
                            (10, Some(b'S')) if mb == b"SourceType" => source_type = mv.as_str(),
                            (14, Some(b'R')) if mb == b"ReadTargetType" => read_tt = Some(mv),
                            (10, Some(b'D')) if mb == b"DamageType" => dmg_type = mv.as_str(),
                            _ => {}
                        }
                    }
                    if source_type == Some("ReadTargetType") {
                        match resolve_simple_target(world, read_tt, ctx, param_override) {
                            SimpleTarget::None => "",
                            SimpleTarget::One(sid) => world
                                .get_entity(sid)
                                .map(|e| normalize_element(&e.element))
                                .unwrap_or(""),
                            SimpleTarget::Fallback => {
                                let eff_ctx = if let Some(pid) = param_override {
                                    ensure_param_ctx(ctx, pid, sub_ctx_cache)
                                } else {
                                    ctx
                                };
                                resolve_target_type(world, read_tt, eff_ctx)
                                    .first()
                                    .and_then(|sid| world.get_entity(sid))
                                    .map(|e| normalize_element(&e.element))
                                    .unwrap_or("")
                            }
                        }
                    } else {
                        normalize_element(dmg_type.unwrap_or(""))
                    }
                }
                Some(Value::String(s)) => normalize_element(s.as_str()),
                _ => "",
            };
            if elem.is_empty() {
                return Ok(inverse);
            }
            let has_weak = |tid: &str| {
                world.get_entity(tid).is_some_and(|e| {
                    e.weaknesses.iter().any(|w| normalize_element(w) == elem)
                        && !e
                            .protected_weaknesses
                            .iter()
                            .any(|w| normalize_element(w) == elem)
                })
            };
            let res = match resolve_simple_target(world, target_type, ctx, param_override) {
                SimpleTarget::None => false,
                SimpleTarget::One(tid) => has_weak(tid),
                SimpleTarget::Fallback => {
                    let eff_ctx = if let Some(pid) = param_override {
                        ensure_param_ctx(ctx, pid, sub_ctx_cache)
                    } else {
                        ctx
                    };
                    resolve_target_type(world, target_type, eff_ctx)
                        .iter()
                        .any(|tid| has_weak(tid))
                }
            };
            Ok(if inverse { !res } else { res })
        }

        (11, Some(b'M')) if sb == b"MDCEMPKNOKN" => {
            let mut query_type: Option<&str> = None;
            let mut rhs_val: Option<&Value> = None;
            let mut cmp_type = "Equal";
            let mut inverse = false;
            for (k, v) in pred {
                let kb = k.as_bytes();
                match (kb.len(), kb.first().copied()) {
                    (11, Some(b'P')) if kb == b"PICEOEEKCIN" => query_type = v.as_str(),
                    (11, Some(b'D')) if kb == b"DPICNGBHFAC" => rhs_val = Some(v),
                    (11, Some(b'E')) if kb == b"EHCHAPPGJDJ" => {
                        if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                            cmp_type = s;
                        }
                    }
                    (7, Some(b'I')) if kb == b"Inverse" => inverse = v.as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            let owner_id = ctx
                .modifier_owner_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.caster_id);
            let lhs = world.elation_points_for_query(owner_id, query_type);
            let rhs = match rhs_val {
                None => 0.0,
                Some(v) => match eval_fixed_num_fast(v, 0.0) {
                    Some(f) => f,
                    None => {
                        let eff_ctx = if let Some(pid) = param_override {
                            ensure_param_ctx(ctx, pid, sub_ctx_cache)
                        } else {
                            ctx
                        };
                        world.eval_dynamic_num(v, eff_ctx, 0.0)
                    }
                },
            };
            apply_inverse(compare_values(lhs, rhs, cmp_type), inverse)
        }

        _ => {
            let eff_ctx = if let Some(pid) = param_override {
                ensure_param_ctx(ctx, pid, sub_ctx_cache)
            } else {
                ctx
            };
            let raw = eval_predicate_rare(world, short, t, pred, eff_ctx)?;
            let inverse = pred_has_inverse_true(pred);
            Ok(if inverse { !raw } else { raw })
        }
    }
}

#[cold]
fn eval_predicate_rare(
    world: &dyn PredicateWorld,
    short: &str,
    full_type: &str,
    pred: &Map<String, Value>,
    ctx: &ExecutionContext,
) -> Result<bool, String> {
    let eval_num = |k: &str, def: f64| -> f64 {
        pred.get(k)
            .map(|v| world.eval_dynamic_num(v, ctx, def))
            .unwrap_or(def)
    };
    let cmp_type = || -> &str {
        pred.get("CompareType")
            .and_then(Value::as_str)
            .unwrap_or("Equal")
    };

    match short {
        "ByIsPropertyValueMinOrMax" => {
            let prop_name = pred
                .get("PropertyRatioType")
                .or_else(|| pred.get("PropertyType"))
                .and_then(Value::as_str)
                .unwrap_or("HPRatio");
            let is_max = pred.get("IsMax").and_then(Value::as_bool).unwrap_or_else(|| {
                pred.get("MinOrMax")
                    .or_else(|| pred.get("CompareType"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains("Max") || s.contains("Highest"))
            });
            let read_val = |tid: &str| -> Option<f64> {
                let e = world.get_entity(tid)?;
                Some(match prop_name {
                    "HPRatio" => {
                        if e.max_hp > 0.0 {
                            e.current_hp / e.max_hp
                        } else {
                            0.0
                        }
                    }
                    "SPRatio" => {
                        if e.max_energy > 0.0 {
                            e.energy / e.max_energy
                        } else {
                            0.0
                        }
                    }
                    "StanceRatio" => {
                        if e.max_toughness > 0.0 {
                            e.current_toughness / e.max_toughness
                        } else {
                            0.0
                        }
                    }
                    "HP" => e.current_hp,
                    "MaxHP" => e.max_hp,
                    "SP" => e.energy,
                    "Speed" => e.speed,
                    other => world.entity_property(tid, other),
                })
            };
            let cmp_spec = pred.get("CompareTargetType");
            let cmp_ids = resolve_target_type(world, cmp_spec, ctx);
            let mut extreme: Option<f64> = None;
            for cid in &cmp_ids {
                if let Some(v) = read_val(cid) {
                    extreme = Some(match extreme {
                        None => v,
                        Some(cur) => {
                            if is_max {
                                cur.max(v)
                            } else {
                                cur.min(v)
                            }
                        }
                    });
                }
            }
            let Some(ext) = extreme else {
                return Ok(false);
            };
            let tgt_ids = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(tgt_ids
                .iter()
                .any(|tid| read_val(tid).is_some_and(|v| (v - ext).abs() <= 1e-6)))
        }

        "ByIsSubTargetOfHpSharedGroup" => {
            let Some(rel_map) = world.relation_group_map("HPShare") else {
                return Ok(false);
            };
            let tgt_ids = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(tgt_ids.iter().any(|tid| rel_map.contains_key(tid)))
        }

        "ByTurnOwnerHasActionInTurn" => Ok(world.turn_primary_action_done()),

        "ByIsCurrentSkillActive" => {
            if ctx.current_skill_type.is_empty() {
                return Ok(false);
            }
            if pred.contains_key("TargetType") {
                let tgt_ids = resolve_target_type(world, pred.get("TargetType"), ctx);
                Ok(tgt_ids.iter().any(|tid| tid == &ctx.caster_id))
            } else {
                Ok(true)
            }
        }

        "ByContainCustomString" => {
            let key = match pred.get("Key") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(o)) => o
                    .get("Hash")
                    .and_then(Value::as_i64)
                    .map(|h| h.to_string())
                    .or_else(|| o.get("Value").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if key.is_empty() {
                return Ok(false);
            }
            Ok(world
                .custom_string_for_ctx(&key, ctx)
                .is_some_and(|s| !s.is_empty()))
        }

        "ByCompareCustomString" => {
            let resolve_str = |v: Option<&Value>| -> String {
                match v {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Object(o)) => {
                        if o.get("Custom").and_then(Value::as_bool) == Some(true) {
                            let k = o.get("Key").and_then(Value::as_str).unwrap_or("");
                            world.custom_string_for_ctx(k, ctx).unwrap_or_default()
                        } else {
                            o.get("Value")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string()
                        }
                    }
                    _ => String::new(),
                }
            };
            let lhs = resolve_str(pred.get("LeftValue"));
            let rhs = resolve_str(pred.get("RightValue"));
            let eq = lhs == rhs;
            Ok(match cmp_type() {
                "NotEqual" => !eq,
                _ => eq,
            })
        }

        "ByCheckInsertAction" => {
            let casters = pred
                .get("CasterIs")
                .map(|v| resolve_target_type(world, Some(v), ctx));
            let action_type = pred.get("ActionTypeIs").and_then(Value::as_str);
            let custom_tag = pred.get("CustomTagIs").and_then(Value::as_str);
            let selection = pred
                .get("Selection")
                .and_then(Value::as_str)
                .unwrap_or("Executing");
            Ok(world.check_insert_action(
                casters.as_deref(),
                action_type,
                custom_tag,
                selection,
                ctx,
            ))
        }

        "ByHasInsertActionByTarget" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let res = !targets.is_empty()
                && world.check_insert_action(Some(&targets), None, None, "Pending", ctx);
            Ok(if pred.get("Inverse").and_then(Value::as_bool).unwrap_or(false) {
                !res
            } else {
                res
            })
        }

        "ByIsFirstInsertAbilityInQueue" => {
            let res = !world.check_insert_action(None, None, None, "Pending", ctx);
            Ok(if pred.get("Inverse").and_then(Value::as_bool).unwrap_or(false) {
                !res
            } else {
                res
            })
        }

        "ByCurrentSkillEffect" => {
            let cur_eff = ctx.current_skill_type.as_str();
            let cur_atk = ctx.current_attack_type.as_str();
            let Some(Value::Array(list)) = pred.get("SkillEffectList") else {
                return Ok(false);
            };
            let matched = list.iter().filter_map(Value::as_str).any(|want| {
                want == cur_eff
                    || want == cur_atk
                    || (want == "Damage"
                        && matches!(
                            cur_eff,
                            "SingleAttack" | "Blast" | "AoEAttack" | "Bounce" | "Damage"
                        ))
            });
            Ok(matched)
        }

        "ByCompareCurrentSkillEffectIsDamaging" => {
            let active = world.current_skill_name();
            let skill = if !active.is_empty() {
                active
            } else {
                ctx.ability_name.as_str()
            };
            let active_actor = world.current_skill_actor();
            let actor = if !active.is_empty() && !active_actor.is_empty() {
                active_actor
            } else if !ctx.caster_id.is_empty() {
                ctx.caster_id.as_str()
            } else {
                ctx.modifier_owner_id.as_deref().unwrap_or("")
            };
            Ok(world.skill_effect_is_damaging(actor, skill))
        }

        "ByDamageSourceContainBehaviorFlag" => {
            let mut flags: Vec<&str> = Vec::new();
            if let Some(Value::Array(arr)) = pred.get("BehaviorFlags") {
                flags.extend(arr.iter().filter_map(Value::as_str));
            }
            if let Some(f) = pred
                .get("BehaviorFlag")
                .or_else(|| pred.get("Flag"))
                .and_then(Value::as_str)
            {
                flags.push(f);
            }
            if flags.is_empty() {
                return Ok(false);
            }
            let in_cb = flags
                .iter()
                .any(|fl| ctx.callback_behavior_flags.iter().any(|x| x == fl));
            if in_cb {
                return Ok(true);
            }
            if let Some(mod_uid) = ctx.callback_modifier_uid {
                if let Some(src_caster) = world.modifier_caster_id(mod_uid) {
                    if flags
                        .iter()
                        .any(|fl| world.has_behavior_flag(src_caster, fl, None))
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        // Body-part / gender headless-simulation deterministic predicates
        "ByIsBodyPart" | "ByIsBodyPartClientOnly" | "ByHeroGender" => Ok(false),

        "ByIsEnemy" => {
            let ta = resolve_target_type(world, pred.get("TargetTypeA"), ctx);
            let tb = resolve_target_type(world, pred.get("TargetTypeB"), ctx);
            let (Some(a), Some(b)) = (
                ta.first().and_then(|id| world.get_entity(id)),
                tb.first().and_then(|id| world.get_entity(id)),
            ) else {
                return Ok(false);
            };
            Ok(a.is_enemy != b.is_enemy)
        }

        "ByTargetIsStanceWeakForCurrentHit" => {
            let t_spec = pred.get("TargetType").unwrap_or_else(|| default_caster_alias());
            let a_spec = pred.get("AttackerType").unwrap_or_else(|| default_caster_alias());
            let targets = resolve_target_type(world, Some(t_spec), ctx);
            let attackers = resolve_target_type(world, Some(a_spec), ctx);
            let elem = ctx
                .damage_meta
                .as_ref()
                .and_then(|m| m.get("DamageElement"))
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    attackers
                        .first()
                        .and_then(|aid| world.get_entity(aid))
                        .map(|e| e.element.as_str())
                })
                .unwrap_or("");
            if elem.is_empty() {
                return Ok(false);
            }
            let norm = normalize_element(elem);
            Ok(targets.iter().any(|tid| {
                world.get_entity(tid).is_some_and(|e| {
                    e.weaknesses
                        .iter()
                        .any(|w| normalize_element(w) == norm)
                })
            }))
        }

        "ByTurnOwnerHasPendingOneMore" => Ok(world.turn_owner_has_pending_one_more()),

        "ByCurrentSkillTargetType" => {
            let is_dyn = match pred.get("IsDynamic") {
                Some(Value::Bool(b)) => *b,
                Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
                _ => false,
            };
            if is_dyn {
                return Ok(!ctx.skill_target_ids.is_empty());
            }
            let want = pred.get("TargetType").and_then(Value::as_str).unwrap_or("");
            Ok(!want.is_empty() && ctx.current_skill_type == want)
        }

        "ByIsEntityActionState" => {
            let t_spec = pred.get("TargetType");
            let targets = resolve_target_type(world, t_spec, ctx);
            let cur_turn = world.current_turn_entity();
            Ok(targets.iter().any(|tid| {
                cur_turn == Some(tid.as_str())
                    || world
                        .get_entity(tid)
                        .is_some_and(|e| e.is_alive() && !e.is_departed)
            }))
        }

        "ByCheckModifierDeathSource" => {
            let want = pred
                .get("DeathSource")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(!want.is_empty() && ctx.change_reason == want)
        }

        "ByCheckIsLimboRevivable" => {
            let t_spec = pred.get("TargetType").unwrap_or_else(|| default_mod_owner_alias());
            let targets = resolve_target_type(world, Some(t_spec), ctx);
            Ok(targets.iter().any(|tid| {
                world
                    .get_entity(tid)
                    .is_some_and(|e| e.in_deathrattle_limbo && !e.vm_limbo_pending)
            }))
        }

        "ByCompareTeamFormationRowIndex" => {
            let t_spec = pred.get("TargetType").unwrap_or_else(|| default_mod_owner_alias());
            let targets = resolve_target_type(world, Some(t_spec), ctx);
            let row_idx = targets
                .first()
                .and_then(|tid| world.get_entity(tid))
                .and_then(|e| e.formation_index)
                .unwrap_or(0.0);
            compare_values(row_idx, eval_num("CompareValue", 0.0), cmp_type())
        }

        "ByIsIndirectDamage" => Ok(ctx
            .damage_tags
            .iter()
            .any(|t| matches!(t.as_str(), "AdditionalDamage" | "DOT" | "Indirect"))),

        "ByIsInCharmAction" => Ok(world.is_in_charm_action()),

        "ByIsControlSkillDisable" => {
            let targets = if let Some(tt) = pred.get("TargetType") {
                resolve_target_type(world, Some(tt), ctx)
            } else {
                vec![ctx.caster_id.clone()]
            };
            let ctrl = pred
                .get("ControlSkillType")
                .and_then(Value::as_str)
                .unwrap_or("ControlSkill01");
            let res = targets
                .iter()
                .any(|t| world.is_control_skill_disabled(t, ctrl));
            Ok(res)
        }

        "ByLocalWin"
        | "ByCompareSpecialAvatarType"
        | "ByCheckCharacterFly"
        | "ByCompareSkillBPChangePreview"
        | "ByHasStanceWeakPreview"
        | "ByIsBodyPartOwner"
        | "ByAnimStateLogicType"
        | "JCBAIKOADID" => Ok(false),

        "EPJLDNFONEE" => {
            let Some(Value::Array(arr)) = pred.get("LJKFAPCKIHF") else {
                return Ok(false);
            };
            let matched = arr.iter().filter_map(Value::as_str).any(|tag| {
                ctx.damage_tags.iter().any(|d| d == tag) || ctx.change_reason == tag
            });
            Ok(matched)
        }

        "IMNNDJAAKBC" => Ok(world.in_elation_time()),

        "KKGGBIEDPKJ" => {
            let want = pred
                .get("GMPGDEINODK")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(!want.is_empty()
                && (ctx.change_reason == want
                    || ctx.param_strings.iter().any(|s| s == want)
                    || ctx.damage_tags.iter().any(|s| s == want)))
        }

        "ByCompareWaveCount" => {
            compare_values(world.current_wave() as f64, eval_num("CompareValue", 1.0), cmp_type())
        }

        "ByIsStageFirstWave" => Ok(world.current_wave() == 1),

        "ByRankActivatedFromLineup" => {
            let aid = pred
                .get("AvatarID")
                .map(|v| world.eval_dynamic_num(v, ctx, 0.0))
                .unwrap_or(0.0)
                .round_ties_even() as i32;
            let req_rank = pred
                .get("Rank")
                .map(|v| world.eval_dynamic_num(v, ctx, 0.0))
                .unwrap_or(0.0)
                .round_ties_even() as i32;
            Ok(aid > 0 && req_rank > 0 && world.is_rank_activated_from_lineup(aid, req_rank))
        }

        "BySkillPointActivated" => {
            let key = pred
                .get("PointTriggerKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(world.is_skill_point_activated(&ctx.caster_id, key))
        }

        "ByIsForbidChangeOthersActionDelay" => {
            let s_spec = match pred.get("TargetType") {
                Some(v) => v,
                None => default_caster_alias(),
            };
            let sources = resolve_target_type(world, Some(s_spec), ctx);
            let delay_targets = resolve_target_type(world, pred.get("ActionDelayTargetType"), ctx);
            Ok(delay_targets
                .iter()
                .any(|tid| world.is_action_delay_locked_for(tid, &sources)))
        }

        "ByCompareAliveEnemyNumber" => {
            let cnt = world
                .entities()
                .iter()
                .filter(|e| {
                    e.is_enemy
                        && !e.is_battle_event_entity()
                        && !e.is_unselectable
                        && e.is_alive()
                })
                .count();
            compare_values(cnt as f64, eval_num("CompareValue", 0.0), cmp_type())
        }

        "ByHaveEnemyAlive" => Ok(world.entities().iter().any(|e| {
            e.is_enemy
                && !e.is_battle_event_entity()
                && !e.vm_limbo_pending
                && !e.is_unselectable
                && (e.current_hp > 0.0 || e.is_infinite_hp)
        })),

        "ByCheckDarkTeamDestroy" => Ok(!world.entities().iter().any(|e| {
            e.is_enemy && !e.is_battle_event_entity() && !e.is_unselectable && e.is_alive()
        })),

        "ByIsTargetUnselectable" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(targets
                .iter()
                .any(|tid| world.get_entity(tid).is_some_and(|e| e.is_unselectable)))
        }

        "ByIsEnableNegativeHP" => {
            if let Some(tt) = pred.get("TargetType") {
                Ok(resolve_target_type(world, Some(tt), ctx)
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.negative_hp_enabled)))
            } else {
                let tid = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(ctx.caster_id.as_str());
                Ok(world.get_entity(tid).is_some_and(|e| e.negative_hp_enabled))
            }
        }

        "ByHasPausedElationTime" => Ok(false),
        "ByIsMazeSkillAffectCurrentWave" => Ok(world.current_wave() == 1),

        "ByContainsParamFlag" => {
            let fl = pred.get("Flag").and_then(Value::as_str).unwrap_or("");
            Ok(!fl.is_empty() && ctx.param_flags.iter().any(|x| x == fl))
        }

        "ByCompareParamString" => {
            let want = str_cow(pred.get("CompareValue"));
            Ok(!want.is_empty() && ctx.param_strings.iter().any(|x| x == want.as_ref()))
        }

        "ByRandomChance" => {
            let chance = eval_num("Chance", 0.0);
            if let Some(res) = world.eval_random_chance(ctx, chance) {
                return Ok(res);
            }
            Ok(chance >= 0.5)
        }

        "ByCheckCustomValueBool" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let key_hash = pred
                .get("Key")
                .and_then(|v| {
                    v.get("Hash")
                        .and_then(Value::as_i64)
                        .map(|h| h as i32)
                        .or_else(|| v.get("Value").and_then(Value::as_str).map(dotnet_hash))
                        .or_else(|| v.as_str().map(dotnet_hash))
                })
                .unwrap_or(0);
            let expected = pred
                .get("ExpectedValue")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let matched = targets.iter().any(|tid| {
                let has_tag = world
                    .get_entity(tid)
                    .is_some_and(|e| e.custom_value_tag_hashes.contains(&key_hash));
                let dyn_nz = world.get_dynamic_value(tid, key_hash, ctx).abs() > 1e-12;
                has_tag || dyn_nz
            });
            Ok(matched == expected)
        }

        "ByCharacterSomatoWidthType" => Ok(false),

        "ByCompareMonsterRank" => {
            let rank_order = |r: &str, is_boss: bool| -> f64 {
                match r {
                    "Minion" => 1.0,
                    "MinionLv2" => 2.0,
                    "Elite" => 3.0,
                    "LittleBoss" => 4.0,
                    "BigBoss" | "Boss" => 5.0,
                    _ => if is_boss { 4.0 } else { 2.0 },
                }
            };
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let rhs = if let Some(cv) = pred.get("CompareValue") {
                world.eval_dynamic_num(cv, ctx, 4.0)
            } else {
                let rstr = pred.get("Rank").and_then(Value::as_str).unwrap_or("Boss");
                rank_order(rstr, true)
            };
            let cmp = cmp_type();
            for tid in targets {
                if let Some(e) = world.get_entity(&tid) {
                    let lhs = rank_order(&e.monster_rank, e.is_boss);
                    if compare_values(lhs, rhs, cmp)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        "ByCompareMonsterPhase" => {
            let rhs = eval_num("CompareValue", 1.0);
            let cmp = cmp_type();
            if let Some(tt) = pred.get("TargetType") {
                for tid in resolve_target_type(world, Some(tt), ctx) {
                    if let Some(e) = world.get_entity(&tid) {
                        let phase = if e.monster_phase > 0 { e.monster_phase } else { 1 };
                        if compare_values(phase as f64, rhs, cmp)? {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            } else if let Some(e) = world.get_entity(ctx.caster_id.as_str()) {
                let phase = if e.monster_phase > 0 { e.monster_phase } else { 1 };
                compare_values(phase as f64, rhs, cmp)
            } else {
                Ok(false)
            }
        }

        "ByIsBattleEventEntity" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(targets.iter().any(|tid| {
                world
                    .get_entity(tid)
                    .is_some_and(|e| e.is_countdown || e.is_battle_event || e.name == "阿哈")
            }))
        }

        "ByCompareMonsterID" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = if let Some(tm) = pred.get("TargetMonsterID") {
                world.eval_dynamic_num(tm, ctx, 0.0).round_ties_even() as i32
            } else {
                str_cow(pred.get("MonsterID")).parse::<i32>().unwrap_or(0)
            };
            Ok(want > 0
                && targets
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.monster_id == want)))
        }

        "ByCompareBattleEventID" => {
            let want = eval_num("TargetBattleEventID", 0.0).round_ties_even() as i32;
            if want <= 0 {
                return Ok(false);
            }
            if let Some(tt) = pred.get("TargetType") {
                let targets = resolve_target_type(world, Some(tt), ctx);
                Ok(targets
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.avatar_id == want)))
            } else {
                Ok(world.has_active_battle_event_id(want))
            }
        }

        "ByAvatarBaseType" => {
            let bt_list = pred.get("BaseTypeList").and_then(Value::as_array);
            let single = if bt_list.is_some_and(|a| a.iter().any(|v| v.as_str().is_some())) {
                Cow::Borrowed("")
            } else {
                str_cow(pred.get("AvatarBaseType"))
            };
            let matches_bt = |bt: &str| -> bool {
                if bt.is_empty() {
                    return false;
                }
                if let Some(arr) = bt_list {
                    if arr.iter().any(|v| v.as_str().is_some()) {
                        return arr.iter().filter_map(Value::as_str).any(|a| a == bt);
                    }
                }
                !single.is_empty() && bt == single.as_ref()
            };
            let check_tid = |tid: &str| -> bool {
                let eff_tid = world
                    .get_entity(tid)
                    .and_then(|e| e.avatar_change_source_id.as_deref())
                    .unwrap_or(tid);
                world
                    .get_entity(eff_tid)
                    .is_some_and(|e| matches_bt(&e.avatar_base_type))
            };
            if let Some(tt) = pred.get("TargetType") {
                Ok(resolve_target_type(world, Some(tt), ctx)
                    .iter()
                    .any(|tid| check_tid(tid)))
            } else {
                Ok(check_tid(ctx.caster_id.as_str()))
            }
        }

        "ByCompareControlSkillEffectIsDamaging" => {
            let tspec = match pred.get("TargetType") {
                Some(v) => v,
                None => default_mod_owner_alias(),
            };
            let targets = resolve_target_type(world, Some(tspec), ctx);
            let ctrl_type = pred
                .get("ControlSkillType")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("ControlSkill01");
            Ok(targets.iter().any(|tid| {
                world.get_entity(tid).is_some_and(|e| {
                    !e.is_memosprite && e.damaging_control_skills.contains(ctrl_type)
                })
            }))
        }

        "ByHasSummonRelation" => {
            let summoners = resolve_target_type(world, pred.get("SummonerType"), ctx);
            if summoners.is_empty() {
                return Ok(false);
            }
            let servants = resolve_target_type(world, pred.get("ServantType"), ctx);
            if summoners.len() <= 8 {
                Ok(servants.iter().any(|sid| {
                    world.get_entity(sid).is_some_and(|e| {
                        e.summoner_name
                            .as_deref()
                            .or(e.master_name.as_deref())
                            .is_some_and(|m| summoners.iter().any(|s| s == m))
                    })
                }))
            } else {
                let sset: FxHashSet<&str> = summoners.iter().map(String::as_str).collect();
                Ok(servants.iter().any(|sid| {
                    world.get_entity(sid).is_some_and(|e| {
                        e.summoner_name
                            .as_deref()
                            .or(e.master_name.as_deref())
                            .is_some_and(|m| sset.contains(m))
                    })
                }))
            }
        }

        "DNILHDGHLGL" => {
            let tspec = pred.get("HILNFHCPEAD").or_else(|| pred.get("TargetType"));
            let targets = resolve_target_type(world, tspec, ctx);
            Ok(targets.iter().any(|tid| world.check_invasion_target(tid)))
        }

        "ByHasSkillTag" => {
            let tag_obj = pred.get("Tag").and_then(Value::as_object);
            let want = (
                tag_obj
                    .and_then(|m| m.get("EnumIndex"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32,
                tag_obj
                    .and_then(|m| m.get("Value"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as i32,
            );
            let check_tid = |tid: &str| -> bool {
                world
                    .get_entity(tid)
                    .is_some_and(|e| e.skill_tags.values().any(|tags| tags.contains(&want)))
            };
            if let Some(tt) = pred.get("TargetType") {
                Ok(resolve_target_type(world, Some(tt), ctx)
                    .iter()
                    .any(|tid| check_tid(tid)))
            } else {
                Ok(check_tid(ctx.caster_id.as_str()))
            }
        }

        "ByTurnOwnerActionPhaseEnd" => Ok(world.in_turn_phase1_end()),

        "ByCompareMonsterTemplateID" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = pred
                .get("TargetMonsterTemplateID")
                .or_else(|| pred.get("TemplateID"))
                .or_else(|| pred.get("MonsterTemplateID"))
                .map(|v| world.eval_dynamic_num(v, ctx, 0.0).round_ties_even() as i32)
                .unwrap_or(0);
            Ok(want > 0
                && targets.iter().any(|tid| {
                    world
                        .get_entity(tid)
                        .is_some_and(|e| e.monster_template_id == want)
                }))
        }

        "ByCompareCharacterID" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = eval_num("TargetCharacterID", 0.0).round_ties_even() as i32;
            Ok(want > 0
                && targets
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.avatar_id == want)))
        }

        "ByCompareStageType" => {
            let want = str_cow(
                pred.get("StageType")
                    .or_else(|| pred.get("CurrentStageType")),
            );
            let cur = world.stage_type();
            Ok(!want.is_empty() && !cur.is_empty() && want.as_ref() == cur)
        }

        "ByCompareStageID" => {
            let cur_sid = world.stage_id() as f64;
            let target_sid = eval_num("StageID", 0.0);
            let cmp_raw = str_cow(pred.get("CompareType"));
            let cmp = if cmp_raw.is_empty() {
                "Equal"
            } else {
                cmp_raw.as_ref()
            };
            compare_values(cur_sid, target_sid, cmp)
        }

        "ByIsCharacterChangeTarget" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(targets
                .iter()
                .any(|tid| world.get_entity(tid).is_some_and(|e| e.is_avatar_change_target)))
        }

        "ByCompareTurnActionEntityTeamType" => {
            let is_dark = world
                .current_turn_entity()
                .and_then(|id| world.get_entity(id))
                .is_some_and(|e| e.is_enemy);
            let want_dark = str_cow(pred.get("Team")).as_ref() == "TeamDark";
            Ok(is_dark == want_dark)
        }

        "ByCompareMonsterUniqueID" => {
            let want = eval_num("TargetMonsterUniqueID", 0.0).round_ties_even() as i32;
            if want <= 0 {
                return Ok(false);
            }
            let check_tid = |tid: &str| -> bool {
                world.get_entity(tid).is_some_and(|e| {
                    (e.monster_template_id > 0
                        && (e.monster_template_id / 10 == want
                            || e.monster_template_id == want))
                        || e.monster_id == want
                        || e.monster_id / 10 == want
                })
            };
            if let Some(tt) = pred.get("TargetType") {
                Ok(resolve_target_type(world, Some(tt), ctx)
                    .iter()
                    .any(|tid| check_tid(tid)))
            } else {
                let tid = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(ctx.caster_id.as_str());
                Ok(check_tid(tid))
            }
        }

        "ByCurrentSkillName" => {
            let cur_skill = world.current_skill_name();
            let check = if !cur_skill.is_empty() {
                cur_skill
            } else {
                ctx.ability_name.as_str()
            };
            if let Some(v) = pred.get("SkillName") {
                let w = str_cow(Some(v));
                if !w.is_empty() && (check == w.as_ref() || check.contains(w.as_ref())) {
                    return Ok(true);
                }
            }
            if let Some(Value::Array(arr)) = pred.get("SkillNameList") {
                for item in arr {
                    let w = str_cow(Some(item));
                    if !w.is_empty() && (check == w.as_ref() || check.contains(w.as_ref())) {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        "ByIsTeamLocationIndexType" => {
            let first_target = if let Some(tt) = pred.get("TargetType") {
                resolve_target_type(world, Some(tt), ctx)
                    .into_iter()
                    .next()
            } else {
                Some(ctx.caster_id.clone())
            };
            let Some(first) = first_target else {
                return Ok(false);
            };
            let team_type = pred
                .get("TeamType")
                .and_then(Value::as_str)
                .unwrap_or("TeamLight");
            let loc_type = pred.get("Type").and_then(Value::as_str).unwrap_or("Min");
            let is_dark = matches!(team_type, "TeamDark" | "Dark");
            let mut n = 0usize;
            let mut idx: Option<usize> = None;
            for e in world.entities() {
                if e.is_enemy == is_dark
                    && e.current_hp > 0.0
                    && !e.is_memosprite
                    && !e.is_countdown
                {
                    if e.name == first {
                        idx = Some(n);
                    }
                    n += 1;
                }
            }
            let Some(idx) = idx else {
                return Ok(false);
            };
            let matched = match loc_type {
                "Min" => idx == 0,
                "Max" => idx + 1 == n,
                "Left" => idx * 2 <= n - 1,
                "Right" => idx * 2 >= n - 1,
                "Medium" => idx > 0 && idx + 1 < n,
                s if s.starts_with("Pos") => s[3..]
                    .parse::<usize>()
                    .is_ok_and(|p| p >= 1 && idx == p - 1),
                _ => false,
            };
            Ok(matched)
        }

        "AGAGMFCPBED" => {
            let targets = resolve_target_type(
                world,
                pred.get("HILNFHCPEAD").or_else(|| pred.get("TargetType")),
                ctx,
            );
            let key_str = format_dynamic_raw_string(
                world,
                pred.get("FHLJGDGMMHK").or_else(|| pred.get("Key")),
                ctx,
            );
            if targets.is_empty() || key_str.is_empty() {
                return Ok(false);
            }
            let kh = dotnet_hash(&key_str);
            let expected = pred
                .get("EKFIEAALOFF")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let val = targets
                .iter()
                .any(|tid| world.get_dynamic_value(tid, kh, ctx).abs() > COMPARE_EPS);
            Ok(val == expected)
        }

        "ByCurrentAudioLanguage" => {
            Ok(str_cow(pred.get("Language")).eq_ignore_ascii_case("cn"))
        }

        "ByCompareChallengeLeft" => {
            compare_values(99.0, eval_num("CompareValue", 0.0), cmp_type())
        }

        "ByCurrentTurnState" => {
            let mut matched = false;
            if let Some(arr) = pred.get("TurnStates").and_then(Value::as_array) {
                for v in arr {
                    match v.as_str() {
                        Some("InsertUltraSkillExecuting") => {
                            if ctx.current_skill_type == "Ultra" {
                                matched = true;
                                break;
                            }
                        }
                        Some("SelfActionExecuting1") => {
                            if world.current_turn_entity() == Some(ctx.caster_id.as_str())
                                && !world.in_insert_action()
                                && ctx.current_skill_type != "Ultra"
                            {
                                matched = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(matched)
        }

        "ByCasterAliveOrLimbo" => {
            let cid = ctx.caster_id.as_str();
            Ok(!cid.is_empty()
                && world
                    .get_entity(cid)
                    .is_some_and(|e| e.is_alive() || e.in_deathrattle_limbo))
        }

        "EMGMPMKEKOD" => {
            let aid = eval_num("ACCJKGEKHKP", 0.0).round_ties_even() as i64;
            if aid <= 0 {
                return Ok(false);
            }
            Ok(world.has_avatar_or_appended(aid as u32))
        }

        "ByTargetLockHP" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lock_key = pred.get("LockKey").and_then(Value::as_str).unwrap_or("");
            if targets.is_empty() {
                let tid = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(ctx.caster_id.as_str());
                Ok(world.has_target_lock_hp(tid, lock_key))
            } else {
                Ok(targets
                    .iter()
                    .any(|tid| world.has_target_lock_hp(tid, lock_key)))
            }
        }

        "ByCheckTargetHPCanBeDamage" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            for tid in &targets {
                let Some(e) = world.get_entity(tid) else {
                    continue;
                };
                if !e.is_alive() || e.in_deathrattle_limbo {
                    continue;
                }
                let max_floor = world.min_locked_hp_floor(tid);
                if max_floor > 0.0 && e.current_hp <= max_floor + 1e-6 {
                    continue;
                }
                return Ok(true);
            }
            Ok(false)
        }

        "ByCompareSkillUsageLimit" => {
            let sk_key = str_cow(
                pred.get("IDFromTriggerKey")
                    .or_else(|| pred.get("SkillName")),
            );
            let delay_req = eval_num("ActionDelay", 1.0).round_ties_even() as i64;
            Ok(world.check_skill_usage_limit(&ctx.caster_id, sk_key.as_ref(), delay_req))
        }

        "ByInfiniteMonsterWaveLeft" => Ok(world.has_infinite_monster_wave_left()),

        "ByBattleHasCertainResult"
        | "ByCompareSomatoType"
        | "NDFKINKPKHF"
        | "LKAKGGLAHGA"
        | "DCGNLKPJHKF"
        | "ByIsHitAllCallBackStack" => Ok(false),

        "ByCompareDamageCustomName" => {
            let want = str_cow(pred.get("CustomName"));
            let got = ctx
                .damage_meta
                .as_ref()
                .and_then(|m| m.get("CustomName"))
                .map(String::as_str)
                .unwrap_or("");
            Ok(got == want.as_ref())
        }

        "ByCompareDamageTag" => {
            if ctx.damage_tags.is_empty() {
                return Ok(false);
            }
            let Some(want_arr) = pred
                .get("DamageTagList")
                .or_else(|| pred.get("DamageTag"))
                .and_then(Value::as_array)
            else {
                return Ok(false);
            };
            let matched = want_arr.iter().any(|tag| match tag {
                Value::Object(m) => {
                    let ei = m.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0);
                    let ev = m.get("Value").and_then(Value::as_i64).unwrap_or(0);
                    ctx.damage_tags
                        .iter()
                        .any(|h| eq_enum_colon_pair(h, ei, ev))
                }
                Value::String(s) => ctx.damage_tags.iter().any(|h| h == s),
                other => {
                    let norm = other.to_string();
                    ctx.damage_tags.iter().any(|h| h == &norm)
                }
            });
            Ok(matched)
        }

        "ByCompareSPChangeTag" => {
            if ctx.sp_change_tags.is_empty() {
                return Ok(false);
            }
            let Some(want_arr) = pred
                .get("TagList")
                .or_else(|| pred.get("Tags"))
                .and_then(Value::as_array)
            else {
                return Ok(false);
            };
            let matched = want_arr.iter().any(|tag| match tag {
                Value::Object(m) => {
                    let ei = m.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let ev = m.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32;
                    ctx.sp_change_tags.contains(&(ei, ev))
                }
                _ => false,
            });
            Ok(matched)
        }

        "ByTargetRelationGroupMemberType" => {
            let targets = resolve_target_type(
                world,
                pred.get("Target").or_else(|| pred.get("TargetType")),
                ctx,
            );
            let rel = pred
                .get("Relation")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("HPShare");
            let mtype = pred.get("MemberType").and_then(Value::as_str).unwrap_or("");
            Ok(world.is_relation_group_member(rel, mtype, &targets))
        }

        "ByRelationGroupType" => {
            let rel = pred
                .get("Relation")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("HPShare");
            Ok(world.has_relation_group(rel))
        }

        "ByCompareModifierCustomEvent" => {
            let (enum_idx, ev_val) = match pred.get("EventType") {
                Some(Value::Object(em)) => (
                    em.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32,
                    em.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32,
                ),
                _ => (0, 0),
            };
            Ok(ctx.custom_event_type == (enum_idx, ev_val))
        }

        "ByIsTopActionDelayTarget" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let mut compare_pool = resolve_target_type(world, pred.get("CompareTargetType"), ctx);
            if let Some(excl_spec) = pred.get("ExcludeTargetType") {
                let excl = resolve_target_type(world, Some(excl_spec), ctx);
                if excl.len() <= 8 {
                    compare_pool.retain(|tid| !excl.iter().any(|x| x == tid));
                } else {
                    let excl_set: FxHashSet<&str> = excl.iter().map(String::as_str).collect();
                    compare_pool.retain(|tid| !excl_set.contains(tid.as_str()));
                }
            }
            Ok(world.is_top_action_delay_target(&targets, &compare_pool))
        }

        // ---- 元素 / 韧性（Stance）谓词族：对齐 ops/predicates.py ----
        "ByCharacterDamageType" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let raw_want: Cow<'_, str> = match pred.get("DamageType") {
                Some(Value::Object(m)) => str_cow(m.get("DamageType")),
                Some(other) => str_cow(Some(other)),
                None => Cow::Borrowed(""),
            };
            let want = normalize_element(raw_want.as_ref());
            Ok(targets.iter().any(|tid| {
                world
                    .get_entity(tid)
                    .is_some_and(|e| normalize_element(&e.element) == want)
            }))
        }

        "ByCompareStance" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp_raw = str_cow(pred.get("CompareType"));
            let cmp = if cmp_raw.is_empty() {
                "Equal"
            } else {
                cmp_raw.as_ref()
            };
            for tid in &targets {
                if let Some(e) = world.get_entity(tid) {
                    if compare_values(e.current_toughness, rhs, cmp)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        "ByCompareStanceRatio" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp_raw = str_cow(pred.get("CompareType"));
            let cmp = if cmp_raw.is_empty() {
                "Equal"
            } else {
                cmp_raw.as_ref()
            };
            let inc_red = pred
                .get("IncludeRedStance")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            for tid in &targets {
                let Some(e) = world.get_entity(tid) else {
                    continue;
                };
                let ratio = if inc_red && e.red_stance_active && e.max_red_stance > 0.0 {
                    e.current_red_stance / e.max_red_stance
                } else if e.max_toughness > 0.0 {
                    e.current_toughness / e.max_toughness
                } else {
                    0.0
                };
                if compare_values(ratio, rhs, cmp)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "ByCompareStanceCount" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lhs = targets
                .first()
                .and_then(|tid| world.get_entity(tid))
                .map(|e| e.current_stance_count as f64)
                .unwrap_or(0.0);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp_raw = str_cow(pred.get("CompareType"));
            let cmp = if cmp_raw.is_empty() {
                "Equal"
            } else {
                cmp_raw.as_ref()
            };
            compare_values(lhs, rhs, cmp)
        }

        "ByCompareRedStanceCount" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lhs = targets
                .first()
                .and_then(|tid| world.get_entity(tid))
                .map(|e| e.red_stance_count as f64)
                .unwrap_or(0.0);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp_raw = str_cow(pred.get("CompareType"));
            let cmp = if cmp_raw.is_empty() {
                "Equal"
            } else {
                cmp_raw.as_ref()
            };
            compare_values(lhs, rhs, cmp)
        }

        "ByContainsRedStance" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            for tid in &targets {
                if let Some(e) = world.get_entity(tid) {
                    if e.red_stance_count > 0
                        || e.red_stance_active
                        || world.has_behavior_flag(tid, "RedStance", None)
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        "ByTargetIsStanceWeak" => {
            let resolved_atk = if let Some(at) = pred.get("AttackerType") {
                resolve_target_type(world, Some(at), ctx)
            } else {
                Vec::new()
            };
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if resolved_atk.is_empty() {
                if !ctx.caster_id.is_empty() {
                    if let Some(a_ent) = world.get_entity(ctx.caster_id.as_str()) {
                        let a_elem = normalize_element(&a_ent.element);
                        if !a_elem.is_empty() {
                            for tid in &targets {
                                if let Some(t_ent) = world.get_entity(tid) {
                                    if t_ent.weaknesses.iter().any(|w| w == a_elem) {
                                        return Ok(true);
                                    }
                                }
                            }
                        }
                    }
                }
                return Ok(false);
            }
            for aid in &resolved_atk {
                let Some(a_ent) = world.get_entity(aid) else {
                    continue;
                };
                let a_elem = normalize_element(&a_ent.element);
                if a_elem.is_empty() {
                    continue;
                }
                for tid in &targets {
                    if let Some(t_ent) = world.get_entity(tid) {
                        if t_ent.weaknesses.iter().any(|w| w == a_elem) {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        }

        "ByIsMatchTeammateCount" => {
            let team_raw = str_cow(pred.get("TeamType"));
            let team = if team_raw.is_empty() {
                "TeamLight"
            } else {
                team_raw.as_ref()
            };
            let want_raw = str_cow(pred.get("CountType"));
            let want_s = if want_raw.is_empty() {
                "Count0"
            } else {
                want_raw.as_ref()
            };
            let want_cnt = want_s
                .strip_prefix("Count")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let is_dark = team == "TeamDark" || team == "Dark";
            let cnt = world
                .entities()
                .iter()
                .filter(|e| {
                    e.is_enemy == is_dark
                        && !e.is_memosprite
                        && !e.is_countdown
                        && !e.is_battle_event
                        && !e.is_unselectable
                        && e.is_alive()
                })
                .count();
            Ok(cnt == want_cnt)
        }

        "ByIsInCharacterIDGroup" => {
            let t_spec = match pred.get("TargetType") {
                Some(v) => v,
                None => default_caster_alias(),
            };
            let targets = resolve_target_type(world, Some(t_spec), ctx);
            let group_name = pred.get("Group").and_then(|v| v.as_str()).unwrap_or("");
            if group_name.is_empty() {
                return Ok(false);
            }
            Ok(targets.iter().any(|tid| {
                let eff_tid = world
                    .get_entity(tid)
                    .and_then(|e| e.avatar_change_source_id.as_deref())
                    .unwrap_or(tid.as_str());
                world.get_entity(eff_tid).is_some_and(|e| {
                    e.avatar_id > 0 && world.is_in_character_id_group(group_name, e.avatar_id)
                })
            }))
        }

        "ByIsGenderType" => {
            let gender = pred
                .get("Gender")
                .and_then(|v| v.as_str())
                .unwrap_or("GENDER_MAN");
            Ok(gender == "GENDER_MAN")
        }

        "ByCheckFightFinish" => {
            let has_enemy = world.entities().iter().any(|e| e.is_enemy && e.is_alive());
            let has_ally = world.entities().iter().any(|e| !e.is_enemy && e.is_alive());
            let has_more_waves = world.has_more_waves();
            Ok((!has_enemy && !has_more_waves) || !has_ally)
        }

        "ByIsTriggeredBlockDamage" => {
            let t_spec = match pred.get("TargetType") {
                Some(v) => v,
                None => default_mod_owner_alias(),
            };
            let targets = resolve_target_type(world, Some(t_spec), ctx);
            Ok(targets.iter().any(|tid| world.is_hit_blocked(tid)))
        }

        "ByDieAnimFinished" | "ByInTurnBasedGameModeState" | "ByBattleMissionTalkFinish" => {
            Ok(true)
        }

        "ByCompareUnusedUltraSkillCount" => {
            let include_insert_action = pred
                .get("IncludeInsertAction")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cnt = world.unused_ultra_skill_count(include_insert_action) as f64;
            let cmp_val = world.eval_dynamic_num(
                pred.get("CompareValue").unwrap_or(&Value::Null),
                ctx,
                0.0,
            );
            compare_values(cnt, cmp_val, cmp_type())
        }

        "ByCompareUnusedInsertAbilityCount" => {
            let cnt = world.unused_insert_ability_count() as f64;
            let cmp_val = world.eval_dynamic_num(
                pred.get("CompareValue").unwrap_or(&Value::Null),
                ctx,
                0.0,
            );
            compare_values(cnt, cmp_val, cmp_type())
        }

        "ByCompareNextUnusedInsertAction" => {
            let Some((next_actor, next_kind, next_tags)) = world.next_unused_insert_action() else {
                return Ok(false);
            };
            if let Some(caster_spec) = pred.get("CasterIs") {
                let want_casters = resolve_target_type(world, Some(caster_spec), ctx);
                if !want_casters.iter().any(|c| c == &next_actor) {
                    return Ok(false);
                }
            }
            if let Some(want_at) = pred.get("ActionTypeIs").and_then(Value::as_str) {
                if !want_at.is_empty() && want_at != next_kind {
                    return Ok(false);
                }
            }
            if let Some(want_tag) = pred.get("CustomTagIs").and_then(Value::as_str) {
                if !want_tag.is_empty() && !next_tags.iter().any(|t| t == want_tag) {
                    return Ok(false);
                }
            }
            Ok(true)
        }

        "ByIsTargetAbleToAction" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if targets.is_empty() {
                return Ok(false);
            }
            Ok(targets.iter().all(|tid| {
                world.get_entity(tid).is_some_and(|e| {
                    !e.vm_limbo_pending
                        && !e.in_deathrattle_limbo
                        && !e.is_departed
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                }) && !world.has_behavior_flag(tid, "DisableAction", None)
                    && !world.has_behavior_flag(tid, "STAT_CTRL", None)
            }))
        }

        "BySimulateSpeedUp"
        | "ByIsAutoBattle"
        | "ByInTimelinePerform"
        | "ByHaveUniqueNameEffect"
        // Python 侧同样恒为 False：引擎不建模空间距离、动画参数、编队横向宽度，
        // 以及"预显示"韧性条表现。（体型宽度已在上面单独置 False。）
        | "ByDistance"
        | "ByPreShowStanceBreak"
        | "ByAnimatorParam"
        | "ByCompareTeamFormationWidth" => Ok(false),

        _ => Err(format!("Unimplemented Predicate type: {full_type}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::target_alias::TargetEntityView;
    use serde_json::json;

    struct DummyPredWorld {
        entities: Vec<TargetEntityView>,
        sp: i32,
        dyns: rustc_hash::FxHashMap<(String, i32), f64>,
    }

    impl TargetWorld for DummyPredWorld {
        fn entities(&self) -> &[TargetEntityView] {
            &self.entities
        }
    }

    impl PredicateWorld for DummyPredWorld {
        fn get_dynamic_value(&self, entity_id: &str, key_hash: i32, _ctx: &ExecutionContext) -> f64 {
            self.dyns
                .get(&(entity_id.to_string(), key_hash))
                .copied()
                .unwrap_or(0.0)
        }
        fn has_modifier(&self, _owner_id: &str, _mod_name: &str, _caster_filter: Option<&str>) -> bool {
            false
        }
        fn has_behavior_flag(
            &self,
            _owner_id: &str,
            _flag: &str,
            _caster_filter: Option<&FxHashSet<String>>,
        ) -> bool {
            false
        }
        fn read_modifier_value(
            &self,
            _owner_id: &str,
            _mod_name: &str,
            _value_type: &str,
            _ctx_mod_uid: Option<u64>,
        ) -> Option<f64> {
            None
        }
        fn read_modifier_dynamic(&self, _mod_uid: u64, _key_hash: i32) -> f64 {
            0.0
        }
        fn is_modifier_alive(&self, _mod_uid: u64) -> bool {
            true
        }
        fn count_status_by_type(
            &self,
            _owner_id: &str,
            _status_type: &str,
            _caster_filter: Option<&FxHashSet<String>>,
        ) -> usize {
            0
        }
        fn current_sp(&self) -> i32 {
            self.sp
        }
    }

    #[test]
    fn test_boolean_and_dynamic_predicates() {
        let mut w = DummyPredWorld {
            entities: vec![TargetEntityView {
                name: "DPS".to_string(),
                current_hp: 600.0,
                max_hp: 1000.0,
                element: "Quantum".to_string(),
                ..Default::default()
            }],
            sp: 4,
            dyns: Default::default(),
        };
        w.dyns.insert(("DPS".to_string(), dotnet_hash("Stack")), 3.0);
        let ctx = ExecutionContext::new("DPS", "Ab");

        let pred = json!({
            "$type": "RPG.GameCore.ByAnd",
            "PredicateList": [
                {
                    "$type": "RPG.GameCore.ByCompareDynamicValue",
                    "DynamicKey": {"Value": "Stack"},
                    "CompareType": "GreaterEqual",
                    "CompareValue": {"FixedValue": {"Value": 3.0}}
                },
                {
                    "$type": "RPG.GameCore.ByCompareBP",
                    "CompareType": "Greater",
                    "CompareValue": {"FixedValue": {"Value": 2.0}}
                },
                {
                    "$type": "RPG.GameCore.ByCompareHPRatio",
                    "TargetType": {"Alias": "Caster"},
                    "CompareType": "LessEqual",
                    "CompareValue": {"FixedValue": {"Value": 0.6}},
                    "Inverse": false
                }
            ]
        });
        assert!(eval_predicate(&w, Some(&pred), &ctx).unwrap());

        let inv = json!({
            "$type": "RPG.GameCore.ByCompareBP",
            "CompareType": "Equal",
            "CompareValue": {"FixedValue": {"Value": 4.0}},
            "Inverse": true
        });
        assert!(!eval_predicate(&w, Some(&inv), &ctx).unwrap());
    }

    #[test]
    fn test_element_and_stance_predicates() {
        let w = DummyPredWorld {
            entities: vec![TargetEntityView {
                name: "Sparkle".to_string(),
                element: "Quantum".to_string(),
                current_toughness: 30.0,
                max_toughness: 120.0,
                weaknesses: vec!["Quantum".to_string(), "Ice".to_string()],
                ..Default::default()
            }],
            sp: 3,
            dyns: Default::default(),
        };
        let ctx = ExecutionContext::new("Sparkle", "Ab");

        // ByCharacterDamageType：本体量子，命中量子、不命中火。
        let hit = json!({
            "$type": "RPG.GameCore.ByCharacterDamageType",
            "TargetType": {"Alias": "Caster"},
            "DamageType": {"DamageType": "Quantum"}
        });
        assert!(eval_predicate(&w, Some(&hit), &ctx).unwrap());
        let miss = json!({
            "$type": "RPG.GameCore.ByCharacterDamageType",
            "TargetType": {"Alias": "Caster"},
            "DamageType": {"DamageType": "Fire"}
        });
        assert!(!eval_predicate(&w, Some(&miss), &ctx).unwrap());

        // ByCompareStance：30/120 韧性。
        let ge = json!({
            "$type": "RPG.GameCore.ByCompareStance",
            "TargetType": {"Alias": "Caster"},
            "CompareType": "GreaterEqual",
            "CompareValue": {"FixedValue": {"Value": 30.0}}
        });
        assert!(eval_predicate(&w, Some(&ge), &ctx).unwrap());
        let gt = json!({
            "$type": "RPG.GameCore.ByCompareStance",
            "TargetType": {"Alias": "Caster"},
            "CompareType": "Greater",
            "CompareValue": {"FixedValue": {"Value": 30.0}}
        });
        assert!(!eval_predicate(&w, Some(&gt), &ctx).unwrap());

        // ByCompareStanceRatio：30/120 = 0.25。
        let ratio = json!({
            "$type": "RPG.GameCore.ByCompareStanceRatio",
            "TargetType": {"Alias": "Caster"},
            "CompareType": "Equal",
            "CompareValue": {"FixedValue": {"Value": 0.25}}
        });
        assert!(eval_predicate(&w, Some(&ratio), &ctx).unwrap());

        // ByTargetIsStanceWeak：默认攻守双方均为 Caster（量子），本体弱量子 → True。
        let weak = json!({
            "$type": "RPG.GameCore.ByTargetIsStanceWeak",
            "TargetType": {"Alias": "Caster"}
        });
        assert!(eval_predicate(&w, Some(&weak), &ctx).unwrap());

        // 距离 / 体型 / 动画参数 / 编队宽度：Python 侧恒为 False。
        for t in [
            "RPG.GameCore.ByDistance",
            "RPG.GameCore.ByCharacterSomatoWidthType",
            "RPG.GameCore.ByPreShowStanceBreak",
            "RPG.GameCore.ByAnimatorParam",
            "RPG.GameCore.ByCompareTeamFormationWidth",
        ] {
            let p = json!({"$type": t});
            assert!(!eval_predicate(&w, Some(&p), &ctx).unwrap(), "{t}");
        }
    }

    #[test]
    fn test_match_teammate_count_predicate() {
        let mk = |name: &str, enemy: bool| TargetEntityView {
            name: name.to_string(),
            is_enemy: enemy,
            current_hp: 100.0,
            max_hp: 100.0,
            ..Default::default()
        };
        let w = DummyPredWorld {
            // 2 名我方存活 + 1 名敌方存活 + 1 名敌方已死（计数时应排除）。
            entities: vec![
                mk("Ally1", false),
                mk("Ally2", false),
                mk("Enemy1", true),
                TargetEntityView {
                    current_hp: 0.0,
                    ..mk("Enemy2", true)
                },
            ],
            sp: 3,
            dyns: Default::default(),
        };
        let ctx = ExecutionContext::new("Ally1", "Ab");

        let light2 = json!({
            "$type": "RPG.GameCore.ByIsMatchTeammateCount",
            "TeamType": "TeamLight",
            "CountType": "Count2"
        });
        assert!(eval_predicate(&w, Some(&light2), &ctx).unwrap());

        let dark1 = json!({
            "$type": "RPG.GameCore.ByIsMatchTeammateCount",
            "TeamType": "TeamDark",
            "CountType": "Count1"
        });
        assert!(eval_predicate(&w, Some(&dark1), &ctx).unwrap());

        // 缺省 CountType → Count0，不应命中 2 人。
        let light_default = json!({
            "$type": "RPG.GameCore.ByIsMatchTeammateCount",
            "TeamType": "TeamLight"
        });
        assert!(!eval_predicate(&w, Some(&light_default), &ctx).unwrap());
    }

    #[test]
    fn test_by_is_contain_modifier_custom_no_hardcoded_fallback() {
        struct ModCheckWorld {
            entities: Vec<TargetEntityView>,
            mods: rustc_hash::FxHashSet<(String, String)>,
        }
        impl TargetWorld for ModCheckWorld {
            fn entities(&self) -> &[TargetEntityView] {
                &self.entities
            }
        }
        impl PredicateWorld for ModCheckWorld {
            fn get_dynamic_value(&self, _: &str, _: i32, _: &ExecutionContext) -> f64 {
                0.0
            }
            fn has_modifier(&self, owner_id: &str, mod_name: &str, _: Option<&str>) -> bool {
                self.mods.contains(&(owner_id.to_string(), mod_name.to_string()))
            }
            fn has_behavior_flag(&self, _: &str, _: &str, _: Option<&FxHashSet<String>>) -> bool {
                false
            }
            fn read_modifier_value(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<u64>,
            ) -> Option<f64> {
                None
            }
            fn read_modifier_dynamic(&self, _: u64, _: i32) -> f64 {
                0.0
            }
            fn is_modifier_alive(&self, _: u64) -> bool {
                true
            }
            fn count_status_by_type(
                &self,
                _: &str,
                _: &str,
                _: Option<&FxHashSet<String>>,
            ) -> usize {
                0
            }
            fn current_sp(&self) -> i32 {
                0
            }
        }

        let mut mods = rustc_hash::FxHashSet::default();
        mods.insert(("DPS".to_string(), "MBattleEvent_Elation_ElationEchoPointBuff".to_string()));
        mods.insert(("DPS".to_string(), "M_ResolvedCustom".to_string()));
        mods.insert(("DPS".to_string(), "M_RefFallback".to_string()));
        let w = ModCheckWorld {
            entities: vec![TargetEntityView {
                name: "DPS".to_string(),
                current_hp: 100.0,
                max_hp: 100.0,
                ..Default::default()
            }],
            mods,
        };

        let pred_no_ref = json!({
            "$type": "RPG.GameCore.ByIsContainModifier",
            "TargetType": {"Alias": "Caster"},
            "ModifierName": {"Custom": true, "Key": "ModKey"}
        });
        let ctx_empty = ExecutionContext::new("DPS", "Ab");
        assert!(!eval_predicate(&w, Some(&pred_no_ref), &ctx_empty).unwrap());

        let mut ctx_set = ExecutionContext::new("DPS", "Ab");
        ctx_set.custom_strings.insert("ModKey".to_string(), "M_ResolvedCustom".to_string());
        assert!(eval_predicate(&w, Some(&pred_no_ref), &ctx_set).unwrap());

        let pred_with_ref = json!({
            "$type": "RPG.GameCore.ByIsContainModifier",
            "TargetType": {"Alias": "Caster"},
            "ModifierName": {"Custom": true, "Key": "ModKey"},
            "ReferenceModifierName": "M_RefFallback"
        });
        assert!(eval_predicate(&w, Some(&pred_with_ref), &ctx_empty).unwrap());
    }

    #[test]
    fn test_by_is_target_able_to_action() {
        struct FlagPredWorld {
            entities: Vec<TargetEntityView>,
            flags: rustc_hash::FxHashSet<(String, String)>,
        }
        impl TargetWorld for FlagPredWorld {
            fn entities(&self) -> &[TargetEntityView] {
                &self.entities
            }
        }
        impl PredicateWorld for FlagPredWorld {
            fn get_dynamic_value(&self, _: &str, _: i32, _: &ExecutionContext) -> f64 {
                0.0
            }
            fn has_modifier(&self, _: &str, _: &str, _: Option<&str>) -> bool {
                false
            }
            fn has_behavior_flag(
                &self,
                owner_id: &str,
                flag: &str,
                _: Option<&FxHashSet<String>>,
            ) -> bool {
                self.flags.contains(&(owner_id.to_string(), flag.to_string()))
            }
            fn read_modifier_value(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<u64>,
            ) -> Option<f64> {
                None
            }
            fn read_modifier_dynamic(&self, _: u64, _: i32) -> f64 {
                0.0
            }
            fn is_modifier_alive(&self, _: u64) -> bool {
                true
            }
            fn count_status_by_type(
                &self,
                _: &str,
                _: &str,
                _: Option<&FxHashSet<String>>,
            ) -> usize {
                0
            }
            fn current_sp(&self) -> i32 {
                0
            }
        }

        let mut flags = rustc_hash::FxHashSet::default();
        flags.insert(("FrozenBoss".to_string(), "DisableAction".to_string()));
        flags.insert(("CtrlBoss".to_string(), "STAT_CTRL".to_string()));
        let w = FlagPredWorld {
            entities: vec![
                TargetEntityView {
                    name: "ReadyBoss".to_string(),
                    is_enemy: true,
                    current_hp: 100.0,
                    max_hp: 100.0,
                    ..Default::default()
                },
                TargetEntityView {
                    name: "FrozenBoss".to_string(),
                    is_enemy: true,
                    current_hp: 100.0,
                    max_hp: 100.0,
                    ..Default::default()
                },
                TargetEntityView {
                    name: "CtrlBoss".to_string(),
                    is_enemy: true,
                    current_hp: 100.0,
                    max_hp: 100.0,
                    ..Default::default()
                },
                TargetEntityView {
                    name: "DeadBoss".to_string(),
                    is_enemy: true,
                    current_hp: 0.0,
                    max_hp: 100.0,
                    ..Default::default()
                },
            ],
            flags,
        };

        let pred = json!({
            "$type": "RPG.GameCore.ByIsTargetAbleToAction",
            "TargetType": {"Alias": "ModifierOwnerEntity"}
        });
        let pred_inv = json!({
            "$type": "RPG.GameCore.ByIsTargetAbleToAction",
            "TargetType": {"Alias": "ModifierOwnerEntity"},
            "Inverse": true
        });

        let mut ctx = ExecutionContext::new("ReadyBoss", "Ab");
        ctx.modifier_owner_id = Some("ReadyBoss".to_string());
        assert!(eval_predicate(&w, Some(&pred), &ctx).unwrap());
        assert!(!eval_predicate(&w, Some(&pred_inv), &ctx).unwrap());

        ctx.modifier_owner_id = Some("FrozenBoss".to_string());
        assert!(!eval_predicate(&w, Some(&pred), &ctx).unwrap());
        assert!(eval_predicate(&w, Some(&pred_inv), &ctx).unwrap());

        ctx.modifier_owner_id = Some("CtrlBoss".to_string());
        assert!(!eval_predicate(&w, Some(&pred), &ctx).unwrap());

        ctx.modifier_owner_id = Some("DeadBoss".to_string());
        assert!(!eval_predicate(&w, Some(&pred), &ctx).unwrap());
    }

    #[test]
    fn test_fast_predicate_paths_element_bitmask_tags_and_inverse() {
        assert_eq!(normalize_element("  qUaNtUm "), "Quantum");
        assert_eq!(normalize_element("THUNDER"), "Lightning");
        assert_eq!(normalize_element("虚数"), "Imaginary");
        assert_eq!(normalize_element("火"), "Fire");
        assert_eq!(normalize_element("unknown"), "");

        let mk = |name: &str, elem: &str, enemy: bool| TargetEntityView {
            name: name.to_string(),
            element: elem.to_string(),
            is_enemy: enemy,
            current_hp: 100.0,
            max_hp: 100.0,
            ..Default::default()
        };
        let mut dyns = rustc_hash::FxHashMap::default();
        dyns.insert(("A1".to_string(), dotnet_hash("Stack")), 2.0);
        let w = DummyPredWorld {
            entities: vec![
                mk("A1", "Quantum", false),
                mk("A2", "Fire", false),
                mk("A3", "Ice", false),
            ],
            sp: 3,
            dyns,
        };

        let mut ctx = ExecutionContext::new("A1", "Ab");
        ctx.current_attack_type = "Ultra".to_string();
        ctx.damage_tags = vec!["1:42".to_string(), "CustomTag".to_string()];

        // ByIsDamageType bitmask path + Inverse
        let dmg_t = json!({
            "$type": "RPG.GameCore.ByIsDamageType",
            "TargetType": {"Alias": "Caster"},
            "DamageTypeList": ["Fire", "Quantum"]
        });
        assert!(eval_predicate(&w, Some(&dmg_t), &ctx).unwrap());
        let dmg_miss = json!({
            "$type": "RPG.GameCore.ByIsDamageType",
            "TargetType": {"Alias": "Caster"},
            "DamageTypeList": ["Fire", "Ice"],
            "Inverse": true
        });
        assert!(eval_predicate(&w, Some(&dmg_miss), &ctx).unwrap());

        // ByAttackType fast path (matches current_attack_type directly)
        let atk_ok = json!({
            "$type": "RPG.GameCore.ByAttackType",
            "AttackTypes": ["Normal", "Ultra"]
        });
        assert!(eval_predicate(&w, Some(&atk_ok), &ctx).unwrap());
        let atk_miss = json!({
            "$type": "RPG.GameCore.ByAttackType",
            "AttackType": "BPSkill"
        });
        assert!(!eval_predicate(&w, Some(&atk_miss), &ctx).unwrap());

        // ByCompareDamageTag zero-alloc enum pair parser
        let tag_ok = json!({
            "$type": "RPG.GameCore.ByCompareDamageTag",
            "DamageTagList": [{"EnumIndex": 1, "Value": 42}]
        });
        assert!(eval_predicate(&w, Some(&tag_ok), &ctx).unwrap());
        let tag_bad = json!({
            "$type": "RPG.GameCore.ByCompareDamageTag",
            "DamageTagList": [{"EnumIndex": 1, "Value": 43}]
        });
        assert!(!eval_predicate(&w, Some(&tag_bad), &ctx).unwrap());

        // ByIsTeamLocationIndexType zero-alloc scan
        let loc_min = json!({
            "$type": "RPG.GameCore.ByIsTeamLocationIndexType",
            "TargetType": {"Alias": "Caster"},
            "TeamType": "TeamLight",
            "Type": "Min"
        });
        assert!(eval_predicate(&w, Some(&loc_min), &ctx).unwrap());
        let loc_max = json!({
            "$type": "RPG.GameCore.ByIsTeamLocationIndexType",
            "TargetType": {"Alias": "Caster"},
            "TeamType": "TeamLight",
            "Type": "Max"
        });
        assert!(!eval_predicate(&w, Some(&loc_max), &ctx).unwrap());

        // ByCompareTarget & ByTargetListIntersects slice fast paths
        let cmp_eq = json!({
            "$type": "RPG.GameCore.ByCompareTarget",
            "TargetType": {"Alias": "Caster"},
            "CompareType": {"Alias": "Caster"}
        });
        assert!(eval_predicate(&w, Some(&cmp_eq), &ctx).unwrap());
        let inter = json!({
            "$type": "RPG.GameCore.ByTargetListIntersects",
            "FirstTargetType": {"Alias": "AllLightTeam"},
            "SecondTargetType": {"Alias": "Caster"}
        });
        assert!(eval_predicate(&w, Some(&inter), &ctx).unwrap());

        // ByCompareDynamicValue with Inverse + non-existent modifier returns inverse
        let dyn_inv = json!({
            "$type": "RPG.GameCore.ByCompareDynamicValue",
            "DynamicKey": {"Value": "Stack"},
            "CompareType": "Equal",
            "CompareValue": {"FixedValue": {"Value": 2.0}},
            "Inverse": true
        });
        assert!(!eval_predicate(&w, Some(&dyn_inv), &ctx).unwrap());
        let mod_missing_inv = json!({
            "$type": "RPG.GameCore.ByCompareModifierValue",
            "ModifierName": "NoSuchMod",
            "CompareValue": {"FixedValue": {"Value": 1.0}},
            "Inverse": true
        });
        assert!(eval_predicate(&w, Some(&mod_missing_inv), &ctx).unwrap());
    }

    #[test]
    fn test_fast_dispatch_param_override_nested_and_edge_cases() {
        // Fast mask helpers (exact + compound)
        assert_eq!(entity_type_mask_bits(""), 0);
        assert_eq!(entity_type_mask_bits("Avatar"), 1 << 2);
        assert_eq!(entity_type_mask_bits("Monster"), 1 << 3);
        assert_eq!(entity_type_mask_bits("Servant"), 1 << 1);
        assert_eq!(entity_type_mask_bits("BattleEvent"), 1 << 0);
        assert_eq!(entity_type_mask_bits("Avatar, Servant"), (1 << 2) | (1 << 1));

        assert_eq!(parse_alive_state_mask("", None), (false, false));
        assert_eq!(parse_alive_state_mask("Alive", None), (false, false));
        assert_eq!(parse_alive_state_mask("Dead", None), (true, false));
        assert_eq!(parse_alive_state_mask("Alive", Some("Dead")), (true, false));
        assert_eq!(parse_alive_state_mask("Dead|Limbo", None), (true, true));
        assert_eq!(parse_alive_state_mask("Revivable", None), (false, true));

        // eval_fixed_num_fast parity
        assert_eq!(eval_fixed_num_fast(&json!(2.5), 9.0), Some(2.5));
        assert_eq!(eval_fixed_num_fast(&json!(true), 9.0), Some(1.0));
        assert_eq!(eval_fixed_num_fast(&json!(null), 9.0), Some(9.0));
        assert_eq!(eval_fixed_num_fast(&json!({"FixedValue": 4.0}), 0.0), Some(4.0));
        assert_eq!(
            eval_fixed_num_fast(&json!({"FixedValue": {"Value": 4.5}}), 0.0),
            Some(4.5)
        );
        assert_eq!(eval_fixed_num_fast(&json!({"Value": 1.25}), 0.0), Some(1.25));
        assert_eq!(
            eval_fixed_num_fast(&json!({"IsDynamic": true, "FixedValue": 4.0}), 0.0),
            None
        );
        assert_eq!(
            eval_fixed_num_fast(&json!({"PostfixExpr": {"OpCodes": ""}}), 0.0),
            None
        );

        struct RichWorld {
            entities: Vec<TargetEntityView>,
            mods: rustc_hash::FxHashSet<(String, String)>,
            dyns: rustc_hash::FxHashMap<(String, i32), f64>,
            global_aliases: rustc_hash::FxHashMap<String, Value>,
        }
        impl TargetWorld for RichWorld {
            fn entities(&self) -> &[TargetEntityView] {
                &self.entities
            }
            fn resolve_global_target_alias(&self, name: &str) -> Option<&Value> {
                self.global_aliases.get(name)
            }
        }
        impl PredicateWorld for RichWorld {
            fn get_dynamic_value(
                &self,
                entity_id: &str,
                key_hash: i32,
                _ctx: &ExecutionContext,
            ) -> f64 {
                self.dyns
                    .get(&(entity_id.to_string(), key_hash))
                    .copied()
                    .unwrap_or(0.0)
            }
            fn has_modifier(&self, owner_id: &str, mod_name: &str, _: Option<&str>) -> bool {
                self.mods.contains(&(owner_id.to_string(), mod_name.to_string()))
            }
            fn has_behavior_flag(&self, _: &str, _: &str, _: Option<&FxHashSet<String>>) -> bool {
                false
            }
            fn read_modifier_value(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Option<u64>,
            ) -> Option<f64> {
                None
            }
            fn read_modifier_dynamic(&self, _: u64, _: i32) -> f64 {
                0.0
            }
            fn is_modifier_alive(&self, _: u64) -> bool {
                true
            }
            fn count_status_by_type(
                &self,
                _: &str,
                _: &str,
                _: Option<&FxHashSet<String>>,
            ) -> usize {
                0
            }
            fn current_sp(&self) -> i32 {
                3
            }
        }

        let mut mods = rustc_hash::FxHashSet::default();
        mods.insert(("E2".to_string(), "M_Mark".to_string()));
        let mut dyns = rustc_hash::FxHashMap::default();
        dyns.insert(("E1".to_string(), dotnet_hash("Charge")), 1.0);
        dyns.insert(("E2".to_string(), dotnet_hash("Charge")), 5.0);
        let mut global_aliases = rustc_hash::FxHashMap::default();
        global_aliases.insert("CustomAlias".to_string(), json!({"Alias": "Caster"}));

        let w = RichWorld {
            entities: vec![
                TargetEntityView {
                    name: "A1".to_string(),
                    is_enemy: false,
                    current_hp: 100.0,
                    max_hp: 100.0,
                    ..Default::default()
                },
                TargetEntityView {
                    name: "E1".to_string(),
                    is_enemy: true,
                    current_hp: 100.0,
                    max_hp: 100.0,
                    ..Default::default()
                },
                TargetEntityView {
                    name: "E2".to_string(),
                    is_enemy: true,
                    current_hp: 0.0,
                    max_hp: 100.0,
                    in_deathrattle_limbo: true,
                    ..Default::default()
                },
            ],
            mods,
            dyns,
            global_aliases,
        };
        let ctx = ExecutionContext::new("A1", "Ab");

        // ByTargetListAny with zero-clone param_override path (ByAnd + ByIsContainModifier + ByTargetTeam + ByTargetEntityType + ByTargetAliveState)
        let list_any = json!({
            "$type": "RPG.GameCore.ByTargetListAny",
            "TargetType": {"Alias": "AllDarkTeam.GetAliveOrLimbo"},
            "Predicate": {
                "$type": "RPG.GameCore.ByAnd",
                "PredicateList": [
                    {"$type": "RPG.GameCore.ByIsContainModifier", "TargetType": {"Alias": "ParamEntity"}, "ModifierName": "M_Mark"},
                    {"$type": "RPG.GameCore.ByTargetTeam", "TargetType": {"Alias": "ParamEntity"}, "Team": "TeamDark"},
                    {"$type": "RPG.GameCore.ByTargetEntityType", "TargetType": {"Alias": "ParamEntity"}, "EntityTypeMask": "Monster"},
                    {"$type": "RPG.GameCore.ByTargetAliveState", "TargetType": {"Alias": "ParamEntity"}, "AliveStateMask": "Alive|Limbo"}
                ]
            }
        });
        assert!(eval_predicate(&w, Some(&list_any), &ctx).unwrap());

        // ByTargetListAll hitting lazy sub_ctx reuse path (ByCompareDynamicValue)
        let list_any_dyn = json!({
            "$type": "RPG.GameCore.ByTargetListAny",
            "TargetType": {"Alias": "AllDarkTeam.GetAliveOrLimbo"},
            "Predicate": {
                "$type": "RPG.GameCore.ByCompareDynamicValue",
                "TargetType": {"Alias": "ParamEntity"},
                "DynamicKey": "Charge",
                "CompareType": "GreaterEqual",
                "CompareValue": {"FixedValue": {"Value": 5.0}}
            }
        });
        assert!(eval_predicate(&w, Some(&list_any_dyn), &ctx).unwrap());

        // Nested ByTargetListAny inside ByTargetListAny preserves outer param_override
        let nested = json!({
            "$type": "RPG.GameCore.ByTargetListAny",
            "TargetType": {"Alias": "AllDarkTeam.GetAliveOrLimbo"},
            "Predicate": {
                "$type": "RPG.GameCore.ByAnd",
                "PredicateList": [
                    {"$type": "RPG.GameCore.ByIsContainModifier", "TargetType": {"Alias": "ParamEntity"}, "ModifierName": "M_Mark"},
                    {
                        "$type": "RPG.GameCore.ByTargetListAll",
                        "TargetType": {"Alias": "AllLightTeam"},
                        "Predicate": {"$type": "RPG.GameCore.ByTargetTeam", "TargetType": {"Alias": "ParamEntity"}, "Team": "TeamLight"}
                    }
                ]
            }
        });
        assert!(eval_predicate(&w, Some(&nested), &ctx).unwrap());

        // ByCompareCharacterNumber with param_override
        let cmp_cnt = json!({
            "$type": "RPG.GameCore.ByCompareCharacterNumber",
            "TargetType": {"Alias": "AllDarkTeam.GetAliveOrLimbo"},
            "AliveOnly": false,
            "Predicate": {
                "$type": "RPG.GameCore.ByIsContainModifier",
                "TargetType": {"Alias": "ParamEntity"},
                "ModifierName": "M_Mark"
            },
            "CompareType": "Equal",
            "CompareValue": 1.0
        });
        assert!(eval_predicate(&w, Some(&cmp_cnt), &ctx).unwrap());

        // Global target alias must bypass fast atomic shortcut
        let g_alias_cmp = json!({
            "$type": "RPG.GameCore.ByCompareTarget",
            "TargetType": {"Alias": "CustomAlias"},
            "CompareType": {"Alias": "Caster"}
        });
        assert!(eval_predicate(&w, Some(&g_alias_cmp), &ctx).unwrap());

        // ByCheckModifierCallBackIsSelf with param_override
        let mut ctx_owner = ExecutionContext::new("A1", "Ab");
        ctx_owner.modifier_owner_id = Some("E2".to_string());
        let is_self_any = json!({
            "$type": "RPG.GameCore.ByTargetListAny",
            "TargetType": {"Alias": "AllDarkTeam.GetAliveOrLimbo"},
            "Predicate": {"$type": "RPG.GameCore.ByCheckModifierCallBackIsSelf"}
        });
        assert!(eval_predicate(&w, Some(&is_self_any), &ctx_owner).unwrap());
    }
}
