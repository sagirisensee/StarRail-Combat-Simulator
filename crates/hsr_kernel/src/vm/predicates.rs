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
use serde_json::Value;

pub const COMPARE_EPS: f64 = 1e-6;

/// Exact parity with `simulator/vm/ops/predicates.py::_compare_values`.
#[inline]
pub fn compare_values(lhs: f64, rhs: f64, cmp_type: &str) -> Result<bool, String> {
    match cmp_type {
        "Equal" => Ok((lhs - rhs).abs() <= COMPARE_EPS),
        "NotEqual" => Ok((lhs - rhs).abs() > COMPARE_EPS),
        "Greater" => Ok(lhs > rhs + COMPARE_EPS),
        "GreaterEqual" => Ok(lhs >= rhs - COMPARE_EPS),
        "Less" => Ok(lhs < rhs - COMPARE_EPS),
        "LessEqual" => Ok(lhs <= rhs + COMPARE_EPS),
        other => Err(format!("Unknown CompareType: {other}")),
    }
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
    let raw = match raw_spec {
        None | Some(Value::Null) => String::new(),
        Some(Value::Object(m)) => m
            .get("RawString")
            .or_else(|| m.get("Value"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    if !raw.contains('{') {
        return raw;
    }
    let owner_id = ctx
        .modifier_owner_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&ctx.caster_id);
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw.as_str();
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

pub fn normalize_element(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "physical" | "物理" => "Physical",
        "fire" | "火" => "Fire",
        "ice" | "冰" => "Ice",
        "lightning" | "thunder" | "雷" => "Lightning",
        "wind" | "风" => "Wind",
        "quantum" | "量子" => "Quantum",
        "imaginary" | "虚数" => "Imaginary",
        _ => "",
    }
}

fn norm_skill_type(s: &str) -> &str {
    match s {
        "BPSkill" | "Skill" => "Skill",
        other => other,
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
    fn regard_as_attack_types(&self, _attacker_id: &str, _orig_attack_type: &str) -> Vec<String> {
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
    let raw = eval_predicate_raw(world, map, ctx)?;
    let inverse = map.get("Inverse").and_then(Value::as_bool).unwrap_or(false);
    Ok(if inverse { !raw } else { raw })
}

fn eval_predicate_raw(
    world: &dyn PredicateWorld,
    pred: &serde_json::Map<String, Value>,
    ctx: &ExecutionContext,
) -> Result<bool, String> {
    let t = pred.get("$type").and_then(Value::as_str).unwrap_or("");
    let eval_num = |k: &str, def: f64| -> f64 {
        pred.get(k)
            .map(|v| world.eval_dynamic_num(v, ctx, def))
            .unwrap_or(def)
    };
    let cmp_type = pred
        .get("CompareType")
        .and_then(Value::as_str)
        .unwrap_or("Equal");

    match t {
        "RPG.GameCore.ByAnd" => {
            if let Some(Value::Array(list)) = pred.get("PredicateList") {
                for p in list {
                    if !eval_predicate(world, Some(p), ctx)? {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        }
        "RPG.GameCore.ByAny" => {
            if let Some(Value::Array(list)) = pred.get("PredicateList") {
                for p in list {
                    if eval_predicate(world, Some(p), ctx)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        "RPG.GameCore.ByNot" => Ok(!eval_predicate(world, pred.get("Predicate"), ctx)?),

        "RPG.GameCore.ByCompareDynamicValue" => {
            let lhs = if let Some(dv) = pred.get("DynamicValue") {
                world.eval_dynamic_num(dv, ctx, 0.0)
            } else {
                let kh = dotnet_hash(&str_val(pred.get("DynamicKey")));
                if pred.get("ContextScope").and_then(Value::as_str) == Some("ContextTaskTemplate") {
                    if let Some(val) = ctx.template_dynamics.as_ref().and_then(|m| m.get(&kh)) {
                        *val
                    } else {
                        let tid = resolve_target_type(world, pred.get("TargetType"), ctx)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| ctx.caster_id.clone());
                        world.get_dynamic_value(&tid, kh, ctx)
                    }
                } else {
                    let tid = if pred.contains_key("TargetType") {
                        resolve_target_type(world, pred.get("TargetType"), ctx)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| ctx.caster_id.clone())
                    } else {
                        ctx.caster_id.clone()
                    };
                    world.get_dynamic_value(&tid, kh, ctx)
                }
            };
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareModifierValue" => {
            let mname = str_val(pred.get("ModifierName"));
            let vtype = pred.get("ValueType").and_then(Value::as_str).unwrap_or("Layer");
            let search_ids = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                let mut ids = vec![ctx.caster_id.clone()];
                if let Some(oid) = &ctx.modifier_owner_id {
                    ids.push(oid.clone());
                }
                ids
            };
            let mut found = None;
            for sid in search_ids {
                if let Some(v) = world.read_modifier_value(&sid, &mname, vtype, ctx.modifier_uid) {
                    found = Some(v);
                    break;
                }
            }
            let Some(lhs) = found else {
                return Ok(false);
            };
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCheckModifierCallBackModifierValue" => {
            // 读取“当前正在回调的 Modifier 实例”的层数/时长（Python 侧为
            // ctx.callback_modifier_instance or ctx.modifier_instance）。
            let Some(uid) = ctx.callback_modifier_uid.or(ctx.modifier_uid) else {
                return Ok(false);
            };
            let vtype = pred
                .get("ValueType")
                .and_then(Value::as_str)
                .unwrap_or("Layer");
            let Some(lhs) = world.read_modifier_value("", "", vtype, Some(uid)) else {
                return Ok(false);
            };
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareParamValue" | "RPG.GameCore.ByCompareChangeValue" => {
            compare_values(ctx.change_value, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareAbilityProperty" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let prop = pred.get("Property").and_then(Value::as_str).unwrap_or("");
            let lhs = targets
                .first()
                .map(|tid| world.entity_property(tid, prop))
                .unwrap_or(0.0);
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareHPRatio" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lhs = targets
                .first()
                .map(|tid| world.entity_property(tid, "HPRatio"))
                .unwrap_or(0.0);
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareHP" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx
                    .modifier_owner_id
                    .clone()
                    .unwrap_or_else(|| ctx.caster_id.clone())]
            };
            let rhs = eval_num("CompareValue", 0.0);
            for tid in targets {
                if let Some(e) = world.get_entity(&tid) {
                    if compare_values(e.current_hp, rhs, cmp_type)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByCompareSPRatio" | "RPG.GameCore.ByCompareSpecialSPRatio" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lhs = targets
                .first()
                .map(|tid| world.entity_property(tid, "SPRatio"))
                .unwrap_or(0.0);
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareBP" => {
            compare_values(world.current_sp() as f64, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareWaveCount" => {
            compare_values(world.current_wave() as f64, eval_num("CompareValue", 1.0), cmp_type)
        }

        "RPG.GameCore.ByIsStageFirstWave" => Ok(world.current_wave() == 1),

        "RPG.GameCore.ByIsContainModifier" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let mname = if let Some(Value::Object(mobj)) = pred.get("ModifierName") {
                if mobj.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                    let ck = mobj.get("Key").and_then(Value::as_str).unwrap_or("");
                    ctx.custom_strings
                        .get(ck)
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| str_val(pred.get("ReferenceModifierName")))
                } else {
                    str_val(pred.get("ModifierName"))
                }
            } else {
                str_val(pred.get("ModifierName"))
            };
            if mname.is_empty() {
                return Ok(false);
            }
            if let Some(spec) = pred.get("CasterFilter") {
                let casters = resolve_target_type(world, Some(spec), ctx);
                if casters.is_empty() {
                    return Ok(false);
                }
                return Ok(targets.iter().any(|tid| {
                    casters
                        .iter()
                        .any(|cid| world.has_modifier(tid, &mname, Some(cid.as_str())))
                }));
            }
            let c_filter = if pred.get("OnlyCheckCasterAdded").and_then(Value::as_bool).unwrap_or(false) {
                Some(ctx.caster_id.as_str())
            } else {
                None
            };
            Ok(targets.iter().any(|tid| world.has_modifier(tid, &mname, c_filter)))
        }

        "RPG.GameCore.ByContainBehaviorFlag" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let flag = pred
                .get("BehaviorFlag")
                .or_else(|| pred.get("Flag"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let cf: Option<FxHashSet<String>> = pred.get("CasterFilter").map(|spec| {
                resolve_target_type(world, Some(spec), ctx).into_iter().collect()
            });
            Ok(targets
                .iter()
                .any(|tid| world.has_behavior_flag(tid, flag, cf.as_ref())))
        }

        "RPG.GameCore.ByRankActivated" => {
            let targets = if pred.get("TargetType").is_some_and(|v| !v.is_null()) {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                let caster_alias = serde_json::json!({"Alias": "Caster"});
                resolve_target_type(world, Some(&caster_alias), ctx)
            };
            let th = pred
                .get("TriggerKey")
                .and_then(|v| v.get("Hash"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            Ok(targets.iter().any(|tid| world.is_rank_activated(tid, th)))
        }

        "RPG.GameCore.ByRankActivatedFromLineup" => {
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

        "RPG.GameCore.BySkillPointActivated" => {
            let key = pred
                .get("PointTriggerKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(world.is_skill_point_activated(&ctx.caster_id, key))
        }

        "RPG.GameCore.ByCompareTarget" => {
            let t1: FxHashSet<String> = resolve_target_type(world, pred.get("TargetType"), ctx)
                .into_iter()
                .collect();
            if t1.is_empty() {
                return Ok(false);
            }
            let t2: FxHashSet<String> = resolve_target_type(world, pred.get("CompareType"), ctx)
                .into_iter()
                .collect();
            Ok(!t2.is_empty() && t1 == t2)
        }

        "RPG.GameCore.ByTargetListIntersects" => {
            let t1: FxHashSet<String> = resolve_target_type(world, pred.get("FirstTargetType"), ctx)
                .into_iter()
                .collect();
            if t1.is_empty() {
                return Ok(false);
            }
            let t2 = resolve_target_type(world, pred.get("SecondTargetType"), ctx);
            Ok(t2.iter().any(|x| t1.contains(x)))
        }

        "RPG.GameCore.ByTargetListAny" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let sub_pred = pred.get("Predicate");
            for tid in targets {
                let sub_ctx = ctx.clone_with_param(Some(tid));
                if eval_predicate(world, sub_pred, &sub_ctx)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByTargetListAll" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if targets.is_empty() {
                return Ok(false);
            }
            let sub_pred = pred.get("Predicate");
            for tid in targets {
                let sub_ctx = ctx.clone_with_param(Some(tid));
                if !eval_predicate(world, sub_pred, &sub_ctx)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }

        "RPG.GameCore.ByTargetTeam" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = pred.get("Team").and_then(Value::as_str).unwrap_or("");
            for tid in targets {
                if tid.is_empty() || tid == "__LEVEL__" {
                    continue;
                }
                let Some(e) = world.get_entity(&tid) else { continue };
                if e.is_battle_event_entity() {
                    if matches!(want, "TeamNeutral" | "Neutral") {
                        return Ok(true);
                    }
                    continue;
                }
                if matches!(want, "TeamDark" | "Dark") && e.is_enemy {
                    return Ok(true);
                }
                if matches!(want, "TeamLight" | "Light") && !e.is_enemy {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByIsTeammate" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            let Some(oent) = world.get_entity(oid) else {
                return Ok(false);
            };
            Ok(targets.iter().any(|tid| {
                tid != "__LEVEL__"
                    && world
                        .get_entity(tid)
                        .is_some_and(|e| e.is_enemy == oent.is_enemy)
            }))
        }

        "RPG.GameCore.ByCurrentSkillType" => {
            let want = pred.get("SkillType").and_then(Value::as_str).unwrap_or("Normal");
            Ok(norm_skill_type(&ctx.current_skill_type) == norm_skill_type(want))
        }

        "RPG.GameCore.ByAttackType" => {
            let mut cur_types: Vec<String> = Vec::new();
            if !ctx.current_attack_type.is_empty() {
                cur_types.push(ctx.current_attack_type.clone());
                let atk_id = ctx
                    .attack_attacker_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ctx.caster_id.as_str());
                if !atk_id.is_empty() {
                    cur_types.extend(world.regard_as_attack_types(atk_id, &ctx.current_attack_type));
                }
            }
            if let Some(Value::Array(list)) = pred.get("AttackTypes") {
                return Ok(list
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| cur_types.iter().any(|c| c == s)));
            }
            let want = pred.get("AttackType").and_then(Value::as_str).unwrap_or("");
            Ok(!want.is_empty() && cur_types.iter().any(|c| c == want))
        }

        "RPG.GameCore.ByIsForbidChangeOthersActionDelay" => {
            let default_caster = serde_json::json!({"Alias": "Caster"});
            let sources = resolve_target_type(
                world,
                pred.get("TargetType").or(Some(&default_caster)),
                ctx,
            );
            let delay_targets = resolve_target_type(world, pred.get("ActionDelayTargetType"), ctx);
            for tid in &delay_targets {
                if world.is_action_delay_locked_for(tid, &sources) {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByCheckModifierCallBackName" => {
            let want = str_val(pred.get("ModifierName"));
            Ok(ctx.callback_modifier_name == want)
        }

        "RPG.GameCore.ByCheckModifierCallBackBehaviorFlag" => {
            let want = pred
                .get("BehaviorFlag")
                .or_else(|| pred.get("Flag"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(ctx.callback_behavior_flags.iter().any(|f| f == want))
        }

        "RPG.GameCore.ByCheckModifierCallBackStatusType"
        | "RPG.GameCore.ByCompareCurrentModifierStatusType" => {
            let want = pred.get("TargetStatusType").and_then(Value::as_str).unwrap_or("");
            Ok(!want.is_empty() && ctx.callback_status_type == want)
        }

        "RPG.GameCore.ByCompareModifierCallBackDynamicValue" => {
            let Some(uid) = ctx.callback_modifier_uid.or(ctx.modifier_uid) else {
                return Ok(false);
            };
            let kh = dotnet_hash(&str_val(pred.get("DynamicKey")));
            let lhs = world.read_modifier_dynamic(uid, kh);
            compare_values(lhs, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCheckModifierCallBackIsSelf" => {
            if let (Some(cb_u), Some(cur_u)) = (ctx.callback_modifier_uid, ctx.modifier_uid) {
                return Ok(cb_u == cur_u);
            }
            let oid = ctx.modifier_owner_id.as_deref().unwrap_or(&ctx.caster_id);
            Ok(!oid.is_empty() && ctx.param_entity_id.as_deref() == Some(oid))
        }

        "RPG.GameCore.ByIsCurrentModifierAlive" => {
            Ok(ctx.modifier_uid.is_some_and(|u| world.is_modifier_alive(u)))
        }

        "RPG.GameCore.ByCompareTargetCount" | "RPG.GameCore.ByCompareTargetCountClientOnly" => {
            let mut targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if pred.get("AliveOnly").and_then(Value::as_bool).unwrap_or(false) {
                targets.retain(|tid| {
                    tid == "__LEVEL__"
                        || world
                            .get_entity(tid)
                            .is_some_and(|e| e.is_alive() && !e.in_deathrattle_limbo)
                });
            }
            compare_values(targets.len() as f64, eval_num("Number", 0.0), cmp_type)
        }

        "RPG.GameCore.ByCompareCharacterNumber" => {
            let mut targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if pred.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true) {
                targets.retain(|tid| {
                    tid == "__LEVEL__"
                        || world
                            .get_entity(tid)
                            .is_some_and(|e| e.is_alive() && !e.in_deathrattle_limbo)
                });
            }
            if let Some(sub_p) = pred.get("Predicate") {
                let mut kept = Vec::new();
                for tid in targets {
                    if eval_predicate(world, Some(sub_p), &ctx.clone_with_param(Some(tid.clone())))? {
                        kept.push(tid);
                    }
                }
                targets = kept;
            }
            let rhs_spec = pred
                .get("CompareNumber")
                .or_else(|| pred.get("Number"))
                .or_else(|| pred.get("CompareValue"));
            let rhs = rhs_spec
                .map(|v| world.eval_dynamic_num(v, ctx, 0.0))
                .unwrap_or(0.0);
            compare_values(targets.len() as f64, rhs, cmp_type)
        }

        "RPG.GameCore.ByCompareAliveEnemyNumber" => {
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
            compare_values(cnt as f64, eval_num("CompareValue", 0.0), cmp_type)
        }

        "RPG.GameCore.ByHaveEnemyAlive" => Ok(world.entities().iter().any(|e| {
            e.is_enemy
                && !e.is_battle_event_entity()
                && !e.vm_limbo_pending
                && !e.is_unselectable
                && (e.current_hp > 0.0 || e.is_infinite_hp)
        })),

        "RPG.GameCore.ByCheckDarkTeamDestroy" => Ok(!world.entities().iter().any(|e| {
            e.is_enemy && !e.is_battle_event_entity() && !e.is_unselectable && e.is_alive()
        })),

        "RPG.GameCore.ByTargetEntityType" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = pred
                .get("EntityType")
                .or_else(|| pred.get("EntityTypeMask"))
                .and_then(Value::as_str)
                .unwrap_or("");
            for tid in targets {
                let Some(e) = world.get_entity(&tid) else { continue };
                if want.contains("BattleEvent") && e.is_battle_event_entity() {
                    return Ok(true);
                }
                if want.contains("Servant") && e.is_memosprite {
                    return Ok(true);
                }
                if want.contains("Avatar")
                    && !e.is_enemy
                    && !e.is_memosprite
                    && !e.is_proxy
                    && !e.is_battle_event_entity()
                {
                    return Ok(true);
                }
                if want.contains("Monster") && e.is_enemy {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByTargetAliveState" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let mask = pred.get("AliveStateMask").and_then(Value::as_str).unwrap_or("");
            let want_dead = mask.contains("Dead")
                || pred.get("AliveState").and_then(Value::as_str) == Some("Dead");
            let allow_limbo = mask.contains("Limbo")
                || mask.contains("Revivable")
                || mask.contains("Deathrattle")
                || mask.contains("Dying");
            for tid in targets {
                let Some(e) = world.get_entity(&tid) else { continue };
                let alive = e.is_alive()
                    || (allow_limbo && (e.in_deathrattle_limbo || e.vm_limbo_pending));
                if !want_dead && alive {
                    return Ok(true);
                }
                if want_dead && !alive {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByIsTargetValid" => {
            let mut targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if pred.get("AliveOnly").and_then(Value::as_bool).unwrap_or(false) {
                let inc = world.include_limbo() || world.include_phase_limbo();
                targets.retain(|tid| {
                    tid == "__LEVEL__"
                        || world.get_entity(tid).is_some_and(|e| {
                            e.is_alive() || (inc && (e.in_deathrattle_limbo || e.vm_limbo_pending))
                        })
                });
            }
            Ok(!targets.is_empty())
        }

        "RPG.GameCore.ByIsTargetUnselectable" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(targets
                .iter()
                .any(|tid| world.get_entity(tid).is_some_and(|e| e.is_unselectable)))
        }
        "RPG.GameCore.ByIsEnableNegativeHP" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx
                    .modifier_owner_id
                    .clone()
                    .unwrap_or_else(|| ctx.caster_id.clone())]
            };
            Ok(targets
                .iter()
                .any(|tid| world.get_entity(tid).is_some_and(|e| e.negative_hp_enabled)))
        }

        "RPG.GameCore.ByIsTurnOwnerEntity" | "RPG.GameCore.ByIsTurnActionEntity" => {
            let Some(cur) = world.current_turn_entity() else {
                return Ok(false);
            };
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx
                    .modifier_owner_id
                    .clone()
                    .unwrap_or_else(|| ctx.caster_id.clone())]
            };
            Ok(targets.iter().any(|t| t == cur))
        }

        "RPG.GameCore.ByStatusCount" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want_st = pred.get("StatusType").and_then(Value::as_str).unwrap_or("Debuff");
            let cf: Option<FxHashSet<String>> = pred.get("CasterFilter").map(|spec| {
                resolve_target_type(world, Some(spec), ctx).into_iter().collect()
            });
            let cnt: usize = targets
                .iter()
                .map(|tid| world.count_status_by_type(tid, want_st, cf.as_ref()))
                .sum();
            let cmp = pred
                .get("CompareType")
                .and_then(Value::as_str)
                .unwrap_or("GreaterEqual");
            compare_values(cnt as f64, eval_num("CompareValue", 0.0), cmp)
        }

        "RPG.GameCore.ByHasStanceWeak" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let raw_elem = match pred.get("WeakType") {
                Some(Value::Object(m)) => {
                    if m.get("SourceType").and_then(Value::as_str) == Some("ReadTargetType") {
                        resolve_target_type(world, m.get("ReadTargetType"), ctx)
                            .first()
                            .and_then(|sid| world.get_entity(sid))
                            .map(|e| e.element.clone())
                            .unwrap_or_default()
                    } else {
                        m.get("DamageType").and_then(Value::as_str).unwrap_or("").to_string()
                    }
                }
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let elem = normalize_element(&raw_elem);
            Ok(!elem.is_empty()
                && targets.iter().any(|tid| {
                    world.get_entity(tid).is_some_and(|e| {
                        e.weaknesses.iter().any(|w| normalize_element(w) == elem)
                            && !e
                                .protected_weaknesses
                                .iter()
                                .any(|w| normalize_element(w) == elem)
                    })
                }))
        }

        "RPG.GameCore.ByIsDamageType" => {
            let mut allowed = FxHashSet::default();
            if let Some(Value::Array(arr)) = pred.get("DamageTypeList") {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        let ne = normalize_element(s);
                        if !ne.is_empty() {
                            allowed.insert(ne);
                        }
                    }
                }
            }
            if allowed.is_empty() {
                if let Some(dt) = pred.get("DamageType") {
                    let s = dt
                        .as_str()
                        .or_else(|| dt.get("DamageType").and_then(Value::as_str))
                        .unwrap_or("");
                    let ne = normalize_element(s);
                    if !ne.is_empty() {
                        allowed.insert(ne);
                    }
                }
            }
            if allowed.is_empty() {
                return Ok(false);
            }
            if let Some(elem) = ctx.damage_meta.as_ref().and_then(|m| m.get("Element")) {
                return Ok(allowed.contains(normalize_element(elem)));
            }
            if pred.contains_key("TargetType") {
                let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
                return Ok(targets.iter().any(|tid| {
                    world
                        .get_entity(tid)
                        .is_some_and(|e| allowed.contains(normalize_element(&e.element)))
                }));
            }
            Ok(false)
        }

        "RPG.GameCore.ByIsDamageCritical" => Ok(ctx
            .damage_data
            .as_ref()
            .and_then(|d| d.get("IsCrit"))
            .is_some_and(|&v| v > 0.5)),

        "RPG.GameCore.ByIsConvertDamage" => Ok(ctx
            .damage_data
            .as_ref()
            .and_then(|d| d.get("IsConvertDamage"))
            .is_some_and(|&v| v > 0.5)),

        "RPG.GameCore.ByIsSplitDamage" => Ok(ctx
            .damage_data
            .as_ref()
            .and_then(|d| d.get("IsSplitDamage"))
            .is_some_and(|&v| v > 0.5)),

        "RPG.GameCore.ByIsInElationTime" => Ok(world.in_elation_time()),
        "RPG.GameCore.ByHasPausedElationTime" => Ok(false),
        "RPG.GameCore.ByIsMazeSkillAffectCurrentWave" => Ok(world.current_wave() == 1),
        "RPG.GameCore.ByIsInsertAction" => {
            Ok(matches!(ctx.current_attack_type.as_str(), "Insert" | "Pursued"))
        }
        "RPG.GameCore.ByContainsParamFlag" => {
            let fl = pred.get("Flag").and_then(Value::as_str).unwrap_or("");
            Ok(!fl.is_empty() && ctx.param_flags.iter().any(|x| x == fl))
        }
        "RPG.GameCore.ByCompareParamString" => {
            let want = str_val(pred.get("CompareValue"));
            Ok(!want.is_empty() && ctx.param_strings.iter().any(|x| x == &want))
        }
        "RPG.GameCore.ByRandomChance" => {
            let chance = eval_num("Chance", 0.0);
            if let Some(res) = world.eval_random_chance(ctx, chance) {
                return Ok(res);
            }
            Ok(chance >= 0.5)
        }
        "RPG.GameCore.ByCheckCustomValueBool" => {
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
        "RPG.GameCore.ByCharacterSomatoWidthType" => Ok(false),
        "RPG.GameCore.ByCompareMonsterRank" => {
            let rank_order = |r: &str, is_boss: bool| -> f64 {
                match r {
                    "Minion" => 1.0,
                    "MinionLv2" => 2.0,
                    "Elite" => 3.0,
                    "LittleBoss" => 4.0,
                    "BigBoss" | "Boss" => 5.0,
                    _ => {
                        if is_boss {
                            4.0
                        } else {
                            2.0
                        }
                    }
                }
            };
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let rhs = if pred.contains_key("CompareValue") {
                eval_num("CompareValue", 4.0)
            } else {
                let rstr = pred.get("Rank").and_then(Value::as_str).unwrap_or("Boss");
                rank_order(rstr, true)
            };
            for tid in targets {
                if let Some(e) = world.get_entity(&tid) {
                    let lhs = rank_order(&e.monster_rank, e.is_boss);
                    if compare_values(lhs, rhs, cmp_type)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        "RPG.GameCore.ByCompareMonsterPhase" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx.caster_id.clone()]
            };
            let rhs = eval_num("CompareValue", 1.0);
            for tid in targets {
                if let Some(e) = world.get_entity(&tid) {
                    let phase = if e.monster_phase > 0 {
                        e.monster_phase
                    } else {
                        1
                    };
                    if compare_values(phase as f64, rhs, cmp_type)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        "RPG.GameCore.ByIsBattleEventEntity" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(targets.iter().any(|tid| {
                world
                    .get_entity(tid)
                    .is_some_and(|e| e.is_countdown || e.is_battle_event || e.name == "阿哈")
            }))
        }
        "RPG.GameCore.ByCompareMonsterID" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = if pred.contains_key("TargetMonsterID") {
                eval_num("TargetMonsterID", 0.0).round_ties_even() as i32
            } else {
                str_val(pred.get("MonsterID")).parse::<i32>().unwrap_or(0)
            };
            Ok(want > 0
                && targets
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.monster_id == want)))
        }
        "RPG.GameCore.ByCompareBattleEventID" => {
            let want = eval_num("TargetBattleEventID", 0.0).round_ties_even() as i32;
            if want <= 0 {
                return Ok(false);
            }
            if pred.contains_key("TargetType") {
                let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
                Ok(targets
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.avatar_id == want)))
            } else {
                Ok(world.has_active_battle_event_id(want))
            }
        }
        "RPG.GameCore.ByAvatarBaseType" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx.caster_id.clone()]
            };
            let mut allowed: Vec<String> = Vec::new();
            if let Some(Value::Array(arr)) = pred.get("BaseTypeList") {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        allowed.push(s.to_string());
                    }
                }
            }
            if allowed.is_empty() {
                let single = str_val(pred.get("AvatarBaseType"));
                if !single.is_empty() {
                    allowed.push(single);
                }
            }
            if allowed.is_empty() {
                return Ok(false);
            }
            Ok(targets.iter().any(|tid| {
                let eff_tid = world
                    .get_entity(tid)
                    .and_then(|e| e.avatar_change_source_id.as_deref())
                    .unwrap_or(tid.as_str());
                world.get_entity(eff_tid).is_some_and(|e| {
                    !e.avatar_base_type.is_empty()
                        && allowed.iter().any(|a| a == &e.avatar_base_type)
                })
            }))
        }
        "RPG.GameCore.ByCompareControlSkillEffectIsDamaging" => {
            let default_target = serde_json::json!({"Alias": "ModifierOwnerEntity"});
            let tspec = pred.get("TargetType").unwrap_or(&default_target);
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
        "RPG.GameCore.ByHasSummonRelation" => {
            let summoners: FxHashSet<String> =
                resolve_target_type(world, pred.get("SummonerType"), ctx)
                    .into_iter()
                    .collect();
            if summoners.is_empty() {
                return Ok(false);
            }
            let servants = resolve_target_type(world, pred.get("ServantType"), ctx);
            Ok(servants.iter().any(|sid| {
                world.get_entity(sid).is_some_and(|e| {
                    e.summoner_name
                        .as_deref()
                        .or(e.master_name.as_deref())
                        .is_some_and(|m| summoners.contains(m))
                })
            }))
        }
        "DNILHDGHLGL" | "RPG.GameCore.DNILHDGHLGL" => {
            let tspec = pred.get("HILNFHCPEAD").or_else(|| pred.get("TargetType"));
            let targets = resolve_target_type(world, tspec, ctx);
            Ok(targets.iter().any(|tid| world.check_invasion_target(tid)))
        }
        "RPG.GameCore.ByHasSkillTag" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx.caster_id.clone()]
            };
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
            Ok(targets.iter().any(|tid| {
                world
                    .get_entity(tid)
                    .is_some_and(|e| e.skill_tags.values().any(|tags| tags.contains(&want)))
            }))
        }
        "RPG.GameCore.ByTurnOwnerActionPhaseEnd" => Ok(world.in_turn_phase1_end()),
        "RPG.GameCore.ByCompareMonsterTemplateID" => {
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
        "RPG.GameCore.ByCompareCharacterID" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let want = eval_num("TargetCharacterID", 0.0).round_ties_even() as i32;
            Ok(want > 0
                && targets
                    .iter()
                    .any(|tid| world.get_entity(tid).is_some_and(|e| e.avatar_id == want)))
        }
        "RPG.GameCore.ByCompareStageType" => {
            let want = str_val(
                pred.get("StageType")
                    .or_else(|| pred.get("CurrentStageType")),
            );
            let cur = world.stage_type();
            Ok(!want.is_empty() && !cur.is_empty() && want == cur)
        }
        "RPG.GameCore.ByCompareStageID" => {
            let cur_sid = world.stage_id() as f64;
            let target_sid = eval_num("StageID", 0.0);
            let cmp_raw = str_val(pred.get("CompareType"));
            let cmp_type = if cmp_raw.is_empty() { "Equal" } else { cmp_raw.as_str() };
            compare_values(cur_sid, target_sid, cmp_type)
        }
        "RPG.GameCore.ByIsCharacterChangeTarget" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            Ok(targets
                .iter()
                .any(|tid| world.get_entity(tid).is_some_and(|e| e.is_avatar_change_target)))
        }
        "RPG.GameCore.ByCompareTurnActionEntityTeamType" => {
            let is_dark = world
                .current_turn_entity()
                .and_then(|id| world.get_entity(id))
                .is_some_and(|e| e.is_enemy);
            let want_dark = str_val(pred.get("Team")) == "TeamDark";
            Ok(is_dark == want_dark)
        }
        "RPG.GameCore.ByCompareMonsterUniqueID" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx
                    .modifier_owner_id
                    .clone()
                    .unwrap_or_else(|| ctx.caster_id.clone())]
            };
            let want = eval_num("TargetMonsterUniqueID", 0.0).round_ties_even() as i32;
            Ok(want > 0
                && targets.iter().any(|tid| {
                    world.get_entity(tid).is_some_and(|e| {
                        (e.monster_template_id > 0
                            && (e.monster_template_id / 10 == want
                                || e.monster_template_id == want))
                            || e.monster_id == want
                            || e.monster_id / 10 == want
                    })
                }))
        }
        "RPG.GameCore.ByCurrentSkillName" => {
            let mut wants: Vec<String> = Vec::new();
            if let Some(v) = pred.get("SkillName") {
                let w = str_val(Some(v));
                if !w.is_empty() {
                    wants.push(w);
                }
            }
            if let Some(Value::Array(arr)) = pred.get("SkillNameList") {
                for item in arr {
                    let w = str_val(Some(item));
                    if !w.is_empty() {
                        wants.push(w);
                    }
                }
            }
            let cur_skill = world.current_skill_name();
            let check = if !cur_skill.is_empty() {
                cur_skill
            } else {
                ctx.ability_name.as_str()
            };
            Ok(wants
                .iter()
                .any(|w| check == w.as_str() || check.contains(w.as_str())))
        }
        "RPG.GameCore.ByIsTeamLocationIndexType" => {
            let targets = if pred.contains_key("TargetType") {
                resolve_target_type(world, pred.get("TargetType"), ctx)
            } else {
                vec![ctx.caster_id.clone()]
            };
            let team_type = pred
                .get("TeamType")
                .and_then(Value::as_str)
                .unwrap_or("TeamLight");
            let loc_type = pred.get("Type").and_then(Value::as_str).unwrap_or("Min");
            let is_dark = matches!(team_type, "TeamDark" | "Dark");
            let pool: Vec<&str> = world
                .entities()
                .iter()
                .filter(|e| {
                    e.is_enemy == is_dark
                        && e.current_hp > 0.0
                        && !e.is_memosprite
                        && !e.is_countdown
                })
                .map(|e| e.name.as_str())
                .collect();
            let Some(first) = targets.first() else {
                return Ok(false);
            };
            let Some(idx) = pool.iter().position(|&n| n == first.as_str()) else {
                return Ok(false);
            };
            let n = pool.len();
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
        "AGAGMFCPBED" | "RPG.GameCore.AGAGMFCPBED" => {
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
        "RPG.GameCore.ByCurrentAudioLanguage" => {
            Ok(str_val(pred.get("Language")).eq_ignore_ascii_case("cn"))
        }
        "RPG.GameCore.ByCompareChallengeLeft" => {
            let rhs = eval_num("CompareValue", 0.0);
            compare_values(99.0, rhs, cmp_type)
        }
        "RPG.GameCore.ByCurrentTurnState" => {
            let has_ultra = pred
                .get("TurnStates")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|v| v.as_str() == Some("InsertUltraSkillExecuting"))
                });
            Ok(has_ultra && ctx.current_skill_type == "Ultra")
        }
        "RPG.GameCore.ByCasterAliveOrLimbo" => {
            let cid = ctx.caster_id.as_str();
            Ok(!cid.is_empty()
                && world
                    .get_entity(cid)
                    .is_some_and(|e| e.is_alive() || e.in_deathrattle_limbo))
        }
        "EMGMPMKEKOD" | "RPG.GameCore.EMGMPMKEKOD" => {
            let aid = eval_num("ACCJKGEKHKP", 0.0).round_ties_even() as i64;
            if aid <= 0 {
                return Ok(false);
            }
            Ok(world.has_avatar_or_appended(aid as u32))
        }
        "MDCEMPKNOKN" => {
            let owner_id = ctx
                .modifier_owner_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.caster_id);
            let query_type = pred.get("PICEOEEKCIN").and_then(Value::as_str);
            let lhs = world.elation_points_for_query(owner_id, query_type);
            let rhs = eval_num("DPICNGBHFAC", 0.0);
            let cmp = pred
                .get("EHCHAPPGJDJ")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Equal");
            compare_values(lhs, rhs, cmp)
        }
        "RPG.GameCore.ByTargetLockHP" => {
            let mut targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            if targets.is_empty() {
                targets.push(
                    ctx.modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone()),
                );
            }
            let lock_key = pred.get("LockKey").and_then(Value::as_str).unwrap_or("");
            Ok(targets
                .iter()
                .any(|tid| world.has_target_lock_hp(tid, lock_key)))
        }
        "RPG.GameCore.ByCheckTargetHPCanBeDamage" => {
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
        "RPG.GameCore.ByCompareSkillUsageLimit" => {
            let sk_key = str_val(
                pred.get("IDFromTriggerKey")
                    .or_else(|| pred.get("SkillName")),
            );
            let delay_req = eval_num("ActionDelay", 1.0).round_ties_even() as i64;
            Ok(world.check_skill_usage_limit(&ctx.caster_id, &sk_key, delay_req))
        }
        "RPG.GameCore.ByInfiniteMonsterWaveLeft" => Ok(world.has_infinite_monster_wave_left()),
        "RPG.GameCore.ByBattleHasCertainResult"
        | "RPG.GameCore.ByCompareSomatoType"
        | "NDFKINKPKHF"
        | "LKAKGGLAHGA"
        | "RPG.GameCore.LKAKGGLAHGA"
        | "RPG.GameCore.ByCheckInsertAction"
        | "DCGNLKPJHKF"
        | "RPG.GameCore.DCGNLKPJHKF"
        | "RPG.GameCore.ByIsHitAllCallBackStack" => Ok(false),

        "RPG.GameCore.ByCompareDamageCustomName" => {
            let want = str_val(pred.get("CustomName"));
            let got = ctx
                .damage_meta
                .as_ref()
                .and_then(|m| m.get("CustomName"))
                .map(String::as_str)
                .unwrap_or("");
            Ok(got == want)
        }
        "RPG.GameCore.ByCompareDamageTag" => {
            if ctx.damage_tags.is_empty() {
                return Ok(false);
            }
            let want_arr = pred
                .get("DamageTagList")
                .or_else(|| pred.get("DamageTag"))
                .and_then(Value::as_array);
            let Some(want_arr) = want_arr else {
                return Ok(false);
            };
            let matched = want_arr.iter().any(|tag| {
                let norm = match tag {
                    Value::Object(m) => format!(
                        "{}:{}",
                        m.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0),
                        m.get("Value").and_then(Value::as_i64).unwrap_or(0)
                    ),
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    other => other.to_string(),
                };
                ctx.damage_tags.iter().any(|h| h == &norm)
            });
            Ok(matched)
        }

        "RPG.GameCore.ByTargetRelationGroupMemberType" => {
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
        "RPG.GameCore.ByRelationGroupType" => {
            let rel = pred
                .get("Relation")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("HPShare");
            Ok(world.has_relation_group(rel))
        }
        "RPG.GameCore.ByCompareModifierCustomEvent" => {
            let (enum_idx, ev_val) = match pred.get("EventType") {
                Some(Value::Object(em)) => (
                    em.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32,
                    em.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32,
                ),
                _ => (0, 0),
            };
            Ok(ctx.custom_event_type == (enum_idx, ev_val))
        }

        "RPG.GameCore.ByIsTopActionDelayTarget" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let mut compare_pool = resolve_target_type(world, pred.get("CompareTargetType"), ctx);
            if let Some(excl_spec) = pred.get("ExcludeTargetType") {
                let excl: FxHashSet<String> =
                    resolve_target_type(world, Some(excl_spec), ctx).into_iter().collect();
                compare_pool.retain(|tid| !excl.contains(tid));
            }
            Ok(world.is_top_action_delay_target(&targets, &compare_pool))
        }

        // ---- 元素 / 韧性（Stance）谓词族：对齐 ops/predicates.py ----
        "RPG.GameCore.ByCharacterDamageType" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let raw_want = match pred.get("DamageType") {
                Some(Value::Object(m)) => m
                    .get("DamageType")
                    .map(|v| str_val(Some(v)))
                    .unwrap_or_default(),
                Some(other) => str_val(Some(other)),
                None => String::new(),
            };
            // 与 Python 一致：want 归一化失败即为空串，仍参与比较。
            let want = normalize_element(&raw_want);
            Ok(targets.iter().any(|tid| {
                world
                    .get_entity(tid)
                    .is_some_and(|e| normalize_element(&e.element) == want)
            }))
        }

        "RPG.GameCore.ByCompareStance" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp = str_val(pred.get("CompareType"));
            let cmp = if cmp.is_empty() { "Equal".to_string() } else { cmp };
            for tid in &targets {
                if let Some(e) = world.get_entity(tid) {
                    if compare_values(e.current_toughness, rhs, &cmp)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByCompareStanceRatio" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp = str_val(pred.get("CompareType"));
            let cmp = if cmp.is_empty() { "Equal".to_string() } else { cmp };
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
                if compare_values(ratio, rhs, &cmp)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        "RPG.GameCore.ByCompareStanceCount" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lhs = targets
                .first()
                .and_then(|tid| world.get_entity(tid))
                .map(|e| e.current_stance_count as f64)
                .unwrap_or(0.0);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp = str_val(pred.get("CompareType"));
            let cmp = if cmp.is_empty() { "Equal".to_string() } else { cmp };
            compare_values(lhs, rhs, &cmp)
        }

        "RPG.GameCore.ByCompareRedStanceCount" => {
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            let lhs = targets
                .first()
                .and_then(|tid| world.get_entity(tid))
                .map(|e| e.red_stance_count as f64)
                .unwrap_or(0.0);
            let rhs = eval_num("CompareValue", 0.0);
            let cmp = str_val(pred.get("CompareType"));
            let cmp = if cmp.is_empty() { "Equal".to_string() } else { cmp };
            compare_values(lhs, rhs, &cmp)
        }

        "RPG.GameCore.ByContainsRedStance" => {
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

        "RPG.GameCore.ByTargetIsStanceWeak" => {
            let attackers = if pred.contains_key("AttackerType") {
                resolve_target_type(world, pred.get("AttackerType"), ctx)
            } else {
                Vec::new()
            };
            let attackers = if attackers.is_empty() {
                if ctx.caster_id.is_empty() {
                    Vec::new()
                } else {
                    vec![ctx.caster_id.clone()]
                }
            } else {
                attackers
            };
            let targets = resolve_target_type(world, pred.get("TargetType"), ctx);
            for aid in &attackers {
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

        "RPG.GameCore.ByIsMatchTeammateCount" => {
            let team = str_val(pred.get("TeamType"));
            let team = if team.is_empty() {
                "TeamLight".to_string()
            } else {
                team
            };
            let want_s = str_val(pred.get("CountType"));
            let want_s = if want_s.is_empty() {
                "Count0".to_string()
            } else {
                want_s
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

        "RPG.GameCore.ByIsInCharacterIDGroup" => {
            let default_caster = serde_json::json!({"Alias": "Caster"});
            let targets = resolve_target_type(
                world,
                pred.get("TargetType").or(Some(&default_caster)),
                ctx,
            );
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

        "RPG.GameCore.ByIsGenderType" => {
            let gender = pred
                .get("Gender")
                .and_then(|v| v.as_str())
                .unwrap_or("GENDER_MAN");
            Ok(gender == "GENDER_MAN")
        }

        "RPG.GameCore.ByCheckFightFinish" => {
            let has_enemy = world.entities().iter().any(|e| e.is_enemy && e.is_alive());
            let has_ally = world.entities().iter().any(|e| !e.is_enemy && e.is_alive());
            let has_more_waves = world.has_more_waves();
            Ok((!has_enemy && !has_more_waves) || !has_ally)
        }

        "RPG.GameCore.ByIsTriggeredBlockDamage" => {
            let default_t = serde_json::json!({"Alias": "ModifierOwnerEntity"});
            let targets = resolve_target_type(world, Some(pred.get("TargetType").unwrap_or(&default_t)), ctx);
            Ok(targets.iter().any(|tid| world.is_hit_blocked(tid)))
        }

        "RPG.GameCore.ByDieAnimFinished"
        | "RPG.GameCore.ByInTurnBasedGameModeState"
        | "RPG.GameCore.ByBattleMissionTalkFinish" => Ok(true),

        "RPG.GameCore.ByCompareUnusedUltraSkillCount" => {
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
            let op = pred.get("CompareType").and_then(Value::as_str).unwrap_or("Equal");
            compare_values(cnt, cmp_val, op)
        }

        "RPG.GameCore.ByCompareUnusedInsertAbilityCount" => {
            let cnt = world.unused_insert_ability_count() as f64;
            let cmp_val = world.eval_dynamic_num(
                pred.get("CompareValue").unwrap_or(&Value::Null),
                ctx,
                0.0,
            );
            let op = pred.get("CompareType").and_then(Value::as_str).unwrap_or("Equal");
            compare_values(cnt, cmp_val, op)
        }

        "RPG.GameCore.ByCompareNextUnusedInsertAction" => {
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
        "RPG.GameCore.ByIsTargetAbleToAction" => {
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
        "RPG.GameCore.BySimulateSpeedUp"
        | "RPG.GameCore.ByIsAutoBattle"
        | "RPG.GameCore.ByInTimelinePerform"
        | "RPG.GameCore.ByHaveUniqueNameEffect"
        // Python 侧同样恒为 False：引擎不建模空间距离、动画参数、编队横向宽度，
        // 以及"预显示"韧性条表现。（体型宽度已在上面单独置 False。）
        | "RPG.GameCore.ByDistance"
        | "RPG.GameCore.ByPreShowStanceBreak"
        | "RPG.GameCore.ByAnimatorParam"
        | "RPG.GameCore.ByCompareTeamFormationWidth" => Ok(false),

        other => Err(format!("Unimplemented Predicate type: {other}")),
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
}
