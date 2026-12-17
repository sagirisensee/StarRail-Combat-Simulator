//! Mechanical RNG truth extraction: AST retarget profiles, bounce/retarget/Aha oracles,
//! random config/chance draws, and card buff observations.

use crate::v2_log::V2BattleLog;
use hsr_data::excel::{unwrap_excel_f64, unwrap_excel_i64};
use hsr_data::{resolve_ability_local_dynamic_floats, AbilityIndex, GameDataLoader};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetargetMode {
    PureDeterministic,
    PureRandom,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetScopeKind {
    Aoe,
    Blast,
    BlastAdjoin,
    Single,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetScope {
    pub kind: DetScopeKind,
    pub repeat: bool,
}

#[derive(Debug, Clone)]
pub struct AbilityRetargetProfile {
    pub mode: RetargetMode,
    pub leading_det_scopes: Vec<DetScope>,
    pub trailing_det_scopes: Vec<DetScope>,
}

const AST_AOE_ALIAS_PREFIXES: &[&str] = &[
    "AllDarkTeam",
    "AllEnemy",
    "AbilityTargetGroup",
    "AttackTargetList",
];

const AST_LOOP_TYPES: &[&str] = &[
    "RPG.GameCore.LoopExecuteTaskList",
    "RPG.GameCore.LoopExecuteTaskListWithInterval",
    "RPG.GameCore.ConditionLoopExecuteTaskList",
    "RPG.GameCore.ConditionLoopExecuteTaskListWithInterval",
];

fn collect_target_aliases(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(m) => {
            if let Some(al) = m.get("Alias").and_then(Value::as_str) {
                if !al.is_empty() {
                    out.push(al.to_string());
                }
            }
            for (k, v) in m {
                if k != "Alias" {
                    collect_target_aliases(v, out);
                }
            }
        }
        Value::Array(a) => {
            for item in a {
                collect_target_aliases(item, out);
            }
        }
        _ => {}
    }
}

fn target_has_shuffle(node: &Value) -> bool {
    match node {
        Value::Object(m) => {
            if m.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.TargetShuffle") {
                return true;
            }
            m.values().any(target_has_shuffle)
        }
        Value::Array(a) => a.iter().any(target_has_shuffle),
        _ => false,
    }
}

fn scope_from_target(target_node: Option<&Value>, param_scope: DetScopeKind) -> DetScopeKind {
    let Some(tn) = target_node else {
        return DetScopeKind::Other;
    };
    let mut aliases = Vec::new();
    collect_target_aliases(tn, &mut aliases);
    if aliases
        .iter()
        .any(|al| AST_AOE_ALIAS_PREFIXES.iter().any(|p| al.starts_with(p)))
    {
        return DetScopeKind::Aoe;
    }
    if aliases.iter().any(|al| al == "AbilityTargetAndAdjoinEntity") {
        return DetScopeKind::Blast;
    }
    if aliases.iter().any(|al| al == "AbilityTargetAdjoinEntity") {
        return DetScopeKind::BlastAdjoin;
    }
    if aliases.iter().any(|al| al == "AbilityTargetEntity") {
        return DetScopeKind::Single;
    }
    if aliases.iter().any(|al| al == "ParamEntity") && param_scope != DetScopeKind::Other {
        return param_scope;
    }
    DetScopeKind::Other
}

fn try_eval_static_loop_count(
    spec: Option<&Value>,
    local_floats: &FxHashMap<i32, f64>,
) -> Option<usize> {
    let spec = spec?;
    if let Some(n) = spec.as_f64() {
        return Some((n.round() as isize).max(0) as usize);
    }
    let m = spec.as_object()?;
    if let Some(pe) = m.get("PostfixExpr") {
        let is_dyn = m.get("IsDynamic").and_then(Value::as_bool).unwrap_or(true);
        if is_dyn || !m.contains_key("FixedValue") {
            let _ = (pe, local_floats);
            return None;
        }
    }
    if let Some(fv) = m.get("FixedValue") {
        let val = unwrap_excel_f64(Some(fv), 0.0);
        return Some((val.round() as isize).max(0) as usize);
    }
    if let Some(v) = m.get("Value") {
        let val = unwrap_excel_f64(Some(v), 0.0);
        return Some((val.round() as isize).max(0) as usize);
    }
    None
}

fn coalesce_det_scopes(scopes: Vec<DetScope>) -> Vec<DetScope> {
    let mut out: Vec<DetScope> = Vec::new();
    for sc in scopes {
        if sc.kind == DetScopeKind::BlastAdjoin {
            if let Some(last) = out.last_mut() {
                if last.kind == DetScopeKind::Single {
                    *last = DetScope {
                        kind: DetScopeKind::Blast,
                        repeat: sc.repeat || last.repeat,
                    };
                    continue;
                }
            }
            out.push(DetScope {
                kind: DetScopeKind::Blast,
                repeat: sc.repeat,
            });
        } else {
            if let Some(last) = out.last_mut() {
                if last.kind == sc.kind && (sc.repeat || last.repeat) {
                    last.repeat = true;
                    continue;
                }
            }
            out.push(sc);
        }
    }
    out
}

fn merge_exclusive_branches(
    branches: Vec<(bool, bool, Vec<DetScope>, Vec<DetScope>)>,
) -> (bool, bool, Vec<DetScope>, Vec<DetScope>) {
    let has_det = branches.iter().any(|r| r.0);
    let has_rand = branches.iter().any(|r| r.1);
    let best_lead = branches
        .iter()
        .filter(|r| !r.2.is_empty())
        .max_by_key(|r| (r.2.len(), r.2.iter().filter(|x| x.repeat).count()))
        .map(|r| r.2.clone())
        .unwrap_or_default();
    let best_trail = branches
        .iter()
        .filter(|r| !r.3.is_empty())
        .max_by_key(|r| (r.3.len(), r.3.iter().filter(|x| x.repeat).count()))
        .map(|r| r.3.clone())
        .unwrap_or_default();
    (has_det, has_rand, best_lead, best_trail)
}

fn ast_norm_attack_type(raw: &str) -> &str {
    match raw {
        "ElationDamage" => "Elation",
        "Insert" => "Follow-Up",
        "Normal" => "Basic",
        "BPSkill" => "Skill",
        "Ultra" => "Ultimate",
        "Servant" => "Servant",
        "TrueDamage" => "True",
        "ElementDamage" => "Break",
        "Dot" => "DoT",
        other => other,
    }
}

fn analyze_ast_slice(
    arr: &[Value],
    ab_idx: &AbilityIndex,
    target_dtype: &str,
    in_random: bool,
    param_seqs: &FxHashMap<String, Value>,
    seen_tpls: &FxHashSet<String>,
    seen_rand_before: bool,
    param_scope: DetScopeKind,
    local_floats: &FxHashMap<i32, f64>,
) -> (bool, bool, Vec<DetScope>, Vec<DetScope>) {
    let mut has_det = false;
    let mut has_rand = false;
    let mut lead = Vec::new();
    let mut trail = Vec::new();
    for item in arr {
        let prior_rand = seen_rand_before || has_rand;
        let (c_det, c_rand, c_lead, c_trail) = analyze_ast_node(
            item,
            ab_idx,
            target_dtype,
            in_random,
            param_seqs,
            seen_tpls,
            prior_rand,
            param_scope,
            local_floats,
        );
        if !prior_rand {
            lead.extend(c_lead);
            if c_rand {
                trail = c_trail;
            }
        } else if !c_rand {
            trail.extend(c_lead);
        } else {
            trail = c_trail;
        }
        has_det = has_det || c_det;
        has_rand = has_rand || c_rand;
    }
    (
        has_det,
        has_rand,
        coalesce_det_scopes(lead),
        coalesce_det_scopes(trail),
    )
}

fn analyze_ast_node(
    node: &Value,
    ab_idx: &AbilityIndex,
    target_dtype: &str,
    in_random: bool,
    param_seqs: &FxHashMap<String, Value>,
    seen_tpls: &FxHashSet<String>,
    seen_rand_before: bool,
    param_scope: DetScopeKind,
    local_floats: &FxHashMap<i32, f64>,
) -> (bool, bool, Vec<DetScope>, Vec<DetScope>) {
    if let Some(arr) = node.as_array() {
        return analyze_ast_slice(
            arr,
            ab_idx,
            target_dtype,
            in_random,
            param_seqs,
            seen_tpls,
            seen_rand_before,
            param_scope,
            local_floats,
        );
    }

    let Some(obj) = node.as_object() else {
        return (false, false, Vec::new(), Vec::new());
    };
    let nt = obj.get("$type").and_then(Value::as_str).unwrap_or("");

    if nt == "RPG.GameCore.IncludeTaskListTemplate" {
        let tpl_name = obj.get("Name").and_then(Value::as_str).unwrap_or("");
        if tpl_name.is_empty() || seen_tpls.contains(tpl_name) {
            return (false, false, Vec::new(), Vec::new());
        }
        let Some(tpl) = ab_idx.get_global_template(tpl_name) else {
            return (false, false, Vec::new(), Vec::new());
        };
        let mut next_params = FxHashMap::default();
        if let Some(sp) = obj.get("TemplateParamSequences").and_then(Value::as_object) {
            for (k, v) in sp {
                next_params.insert(k.clone(), v.clone());
            }
        }
        let mut next_param_scope = if let Some(pt) = obj.get("ParamTarget") {
            scope_from_target(Some(pt), param_scope)
        } else {
            param_scope
        };
        if next_param_scope == DetScopeKind::Other && param_scope != DetScopeKind::Other {
            next_param_scope = param_scope;
        }
        let mut next_seen = seen_tpls.clone();
        next_seen.insert(tpl_name.to_string());
        return analyze_ast_slice(
            tpl,
            ab_idx,
            target_dtype,
            in_random,
            &next_params,
            &next_seen,
            seen_rand_before,
            next_param_scope,
            local_floats,
        );
    }

    if nt == "RPG.GameCore.TaskTemplateFetchParamSequence" {
        let pname = obj.get("ParamName").and_then(Value::as_str).unwrap_or("");
        let Some(pseq) = param_seqs.get(pname).and_then(Value::as_object) else {
            return (false, false, Vec::new(), Vec::new());
        };
        let tlist = pseq.get("TaskList").unwrap_or(&Value::Null);
        return analyze_ast_node(
            tlist,
            ab_idx,
            target_dtype,
            in_random,
            param_seqs,
            seen_tpls,
            seen_rand_before,
            param_scope,
            local_floats,
        );
    }

    if nt == "RPG.GameCore.DamageByAttackProperty" {
        let Some(ap) = obj.get("AttackProperty").and_then(Value::as_object) else {
            return (false, false, Vec::new(), Vec::new());
        };
        let ftype = ap.get("FormulaType").and_then(Value::as_str).unwrap_or("");
        if matches!(ftype, "ByBreakDamage" | "ByPureDamage") {
            return (false, false, Vec::new(), Vec::new());
        }
        let raw_atype = ap.get("AttackType").and_then(Value::as_str).unwrap_or("");
        let norm_atype = ast_norm_attack_type(raw_atype);
        if matches!(norm_atype, "True" | "Break" | "DoT") {
            return (false, false, Vec::new(), Vec::new());
        }
        if !target_dtype.is_empty() && !norm_atype.is_empty() && norm_atype != target_dtype {
            return (false, false, Vec::new(), Vec::new());
        }
        let tgt_node = obj.get("TargetType");
        if in_random || tgt_node.is_some_and(target_has_shuffle) {
            return (false, true, Vec::new(), Vec::new());
        }
        let sc = scope_from_target(tgt_node, param_scope);
        return (
            true,
            false,
            vec![DetScope {
                kind: sc,
                repeat: false,
            }],
            Vec::new(),
        );
    }

    if matches!(nt, "RPG.GameCore.Retarget" | "GLOABNLLLEL") {
        let tgt_node = obj.get("TargetType");
        let is_rand = (obj.get("ByRandom").and_then(Value::as_bool).unwrap_or(false)
            && obj.contains_key("MaxNumber"))
            || tgt_node.is_some_and(target_has_shuffle);
        let mut sub_scope = if tgt_node.is_some() {
            scope_from_target(tgt_node, param_scope)
        } else {
            param_scope
        };
        if sub_scope == DetScopeKind::Other && param_scope != DetScopeKind::Other {
            sub_scope = param_scope;
        }
        let mut branches = Vec::new();
        for (bkey, b_rand, b_scope) in [
            ("TaskList", in_random || is_rand, sub_scope),
            ("FailedTaskList", in_random, param_scope),
        ] {
            if let Some(tlist) = obj.get(bkey) {
                if !tlist.is_null() {
                    branches.push(analyze_ast_node(
                        tlist,
                        ab_idx,
                        target_dtype,
                        b_rand,
                        param_seqs,
                        seen_tpls,
                        seen_rand_before,
                        b_scope,
                        local_floats,
                    ));
                }
            }
        }
        return if branches.is_empty() {
            (false, false, Vec::new(), Vec::new())
        } else {
            merge_exclusive_branches(branches)
        };
    }

    if AST_LOOP_TYPES.contains(&nt) {
        let Some(body) = obj.get("TaskList") else {
            return (false, false, Vec::new(), Vec::new());
        };
        if body.is_null() {
            return (false, false, Vec::new(), Vec::new());
        }
        let (c_det, c_rand, c_lead, c_trail) = analyze_ast_node(
            body,
            ab_idx,
            target_dtype,
            in_random,
            param_seqs,
            seen_tpls,
            seen_rand_before,
            param_scope,
            local_floats,
        );
        if !c_det && !c_rand {
            return (false, false, Vec::new(), Vec::new());
        }
        if c_det && !c_rand {
            if matches!(
                nt,
                "RPG.GameCore.LoopExecuteTaskList" | "RPG.GameCore.LoopExecuteTaskListWithInterval"
            ) {
                if let Some(n_static) =
                    try_eval_static_loop_count(obj.get("MaxLoopCount"), local_floats)
                {
                    if n_static == 0 {
                        return (false, false, Vec::new(), Vec::new());
                    }
                    if n_static <= 16 {
                        let mut repeated = Vec::with_capacity(c_lead.len() * n_static);
                        for _ in 0..n_static {
                            repeated.extend(c_lead.iter().copied());
                        }
                        return (true, false, coalesce_det_scopes(repeated), Vec::new());
                    }
                }
            }
            let rep_lead = c_lead
                .into_iter()
                .map(|sc| DetScope {
                    kind: sc.kind,
                    repeat: true,
                })
                .collect();
            return (true, false, coalesce_det_scopes(rep_lead), Vec::new());
        }
        if c_rand && !c_det {
            return (false, true, Vec::new(), Vec::new());
        }
        return (true, true, c_lead, c_trail);
    }

    if nt == "RPG.GameCore.PredicateTaskList" {
        let mut branches = Vec::new();
        for bkey in ["SuccessTaskList", "FailedTaskList"] {
            if let Some(tlist) = obj.get(bkey) {
                if !tlist.is_null() {
                    branches.push(analyze_ast_node(
                        tlist,
                        ab_idx,
                        target_dtype,
                        in_random,
                        param_seqs,
                        seen_tpls,
                        seen_rand_before,
                        param_scope,
                        local_floats,
                    ));
                }
            }
        }
        return if branches.is_empty() {
            (false, false, Vec::new(), Vec::new())
        } else {
            merge_exclusive_branches(branches)
        };
    }

    if nt == "RPG.GameCore.SwitchCase" {
        let mut branches = Vec::new();
        if let Some(items) = obj.get("TaskList").and_then(Value::as_array) {
            for item in items {
                if let Some(stl) = item.get("SuccessTaskList") {
                    if !stl.is_null() {
                        branches.push(analyze_ast_node(
                            stl,
                            ab_idx,
                            target_dtype,
                            in_random,
                            param_seqs,
                            seen_tpls,
                            seen_rand_before,
                            param_scope,
                            local_floats,
                        ));
                    }
                }
            }
        }
        if let Some(dtl) = obj.get("DefaultTaskList") {
            if !dtl.is_null() {
                branches.push(analyze_ast_node(
                    dtl,
                    ab_idx,
                    target_dtype,
                    in_random,
                    param_seqs,
                    seen_tpls,
                    seen_rand_before,
                    param_scope,
                    local_floats,
                ));
            }
        }
        return if branches.is_empty() {
            (false, false, Vec::new(), Vec::new())
        } else {
            merge_exclusive_branches(branches)
        };
    }

    if nt == "RPG.GameCore.SwitchCaseByDynamicValue" {
        let mut branches = Vec::new();
        if let Some(items) = obj.get("CaseTaskList").and_then(Value::as_array) {
            for item in items {
                if let Some(tl) = item.get("TaskList") {
                    if !tl.is_null() {
                        branches.push(analyze_ast_node(
                            tl,
                            ab_idx,
                            target_dtype,
                            in_random,
                            param_seqs,
                            seen_tpls,
                            seen_rand_before,
                            param_scope,
                            local_floats,
                        ));
                    }
                }
            }
        }
        if let Some(dtl) = obj.get("DefaultTaskList") {
            if !dtl.is_null() {
                branches.push(analyze_ast_node(
                    dtl,
                    ab_idx,
                    target_dtype,
                    in_random,
                    param_seqs,
                    seen_tpls,
                    seen_rand_before,
                    param_scope,
                    local_floats,
                ));
            }
        }
        return if branches.is_empty() {
            (false, false, Vec::new(), Vec::new())
        } else {
            merge_exclusive_branches(branches)
        };
    }

    if nt == "RPG.GameCore.RandomConfig" {
        let mut branches = Vec::new();
        if let Some(items) = obj.get("TaskList").and_then(Value::as_array) {
            for item in items {
                branches.push(analyze_ast_node(
                    item,
                    ab_idx,
                    target_dtype,
                    in_random,
                    param_seqs,
                    seen_tpls,
                    seen_rand_before,
                    param_scope,
                    local_floats,
                ));
            }
        }
        return if branches.is_empty() {
            (false, false, Vec::new(), Vec::new())
        } else {
            merge_exclusive_branches(branches)
        };
    }

    let mut seq_parts = Vec::new();
    for skey in [
        "OnStart",
        "TaskList",
        "ExecuteTaskList",
        "SuccessTaskList",
        "FailedTaskList",
        "DefaultTaskList",
    ] {
        if let Some(sub) = obj.get(skey) {
            if let Some(arr) = sub.as_array() {
                seq_parts.extend(arr.iter().cloned());
            } else if sub.is_object() {
                seq_parts.push(sub.clone());
            }
        }
    }
    if seq_parts.is_empty() {
        return (false, false, Vec::new(), Vec::new());
    }
    analyze_ast_node(
        &Value::Array(seq_parts),
        ab_idx,
        target_dtype,
        in_random,
        param_seqs,
        seen_tpls,
        seen_rand_before,
        param_scope,
        local_floats,
    )
}

fn lookup_modifier_callbacks<'a>(
    ab_idx: &'a AbilityIndex,
    modifier_name: &str,
    ability_name: &str,
) -> Option<Vec<&'a Value>> {
    let mut mod_dict = ab_idx.get_global_modifier(modifier_name);
    if mod_dict.is_none() {
        if let Some((parent_ab, _)) = ab_idx.ability_modifier_sources.get(modifier_name) {
            if let Some(ab) = ab_idx.get_ability(parent_ab) {
                mod_dict = ab.get("Modifiers").and_then(|m| m.get(modifier_name));
            }
        }
    }
    if mod_dict.is_none() && !ability_name.is_empty() {
        if let Some(ab) = ab_idx.get_ability(ability_name) {
            mod_dict = ab.get("Modifiers").and_then(|m| m.get(modifier_name));
        }
    }
    let mdef = mod_dict?;
    let cbs = mdef.get("_CallbackList").and_then(Value::as_array);
    let out = cbs
        .map(|arr| {
            arr.iter()
                .filter_map(|cb| cb.get("CallbackConfig").filter(|v| !v.is_null()))
                .collect()
        })
        .unwrap_or_default();
    Some(out)
}

fn get_ability_retarget_profile(
    ab_idx: &AbilityIndex,
    ability_name: &str,
    modifier_name: &str,
    damage_type: &str,
    cache: &mut FxHashMap<(String, String, String), AbilityRetargetProfile>,
) -> AbilityRetargetProfile {
    let key = (
        ability_name.to_string(),
        modifier_name.to_string(),
        damage_type.to_string(),
    );
    if let Some(prof) = cache.get(&key) {
        return prof.clone();
    }

    let empty_params = FxHashMap::default();
    let empty_seen = FxHashSet::default();
    let empty_floats = FxHashMap::default();
    let mut found_ast = false;
    let mut res: Option<(bool, bool, Vec<DetScope>, Vec<DetScope>)> = None;

    if !modifier_name.is_empty() {
        if let Some(cb_lists) = lookup_modifier_callbacks(ab_idx, modifier_name, ability_name) {
            found_ast = true;
            let cb_res: Vec<_> = cb_lists
                .into_iter()
                .map(|cbl| {
                    analyze_ast_node(
                        cbl,
                        ab_idx,
                        damage_type,
                        false,
                        &empty_params,
                        &empty_seen,
                        false,
                        DetScopeKind::Other,
                        &empty_floats,
                    )
                })
                .collect();
            if !cb_res.is_empty() {
                let merged = merge_exclusive_branches(cb_res);
                if merged.0 || merged.1 {
                    res = Some(merged);
                }
            }
        }
    }

    if res.is_none() && !ability_name.is_empty() {
        if let Some(ab) = ab_idx.get_ability(ability_name) {
            found_ast = true;
            let ab_floats = resolve_ability_local_dynamic_floats(ab);
            let on_start = ab.get("OnStart").unwrap_or(&Value::Null);
            res = Some(analyze_ast_node(
                on_start,
                ab_idx,
                damage_type,
                false,
                &empty_params,
                &empty_seen,
                false,
                DetScopeKind::Other,
                &ab_floats,
            ));
        } else if let Some(cb_lists_ab) = lookup_modifier_callbacks(ab_idx, ability_name, "") {
            found_ast = true;
            let cb_res: Vec<_> = cb_lists_ab
                .into_iter()
                .map(|cbl| {
                    analyze_ast_node(
                        cbl,
                        ab_idx,
                        damage_type,
                        false,
                        &empty_params,
                        &empty_seen,
                        false,
                        DetScopeKind::Other,
                        &empty_floats,
                    )
                })
                .collect();
            res = Some(if cb_res.is_empty() {
                (false, false, Vec::new(), Vec::new())
            } else {
                merge_exclusive_branches(cb_res)
            });
        } else if let Some(tpl) = ab_idx.get_global_template(ability_name) {
            found_ast = true;
            let mut seen_init = FxHashSet::default();
            seen_init.insert(ability_name.to_string());
            res = Some(analyze_ast_slice(
                tpl,
                ab_idx,
                damage_type,
                false,
                &empty_params,
                &seen_init,
                false,
                DetScopeKind::Other,
                &empty_floats,
            ));
        }
    }

    let prof = if !found_ast || res.is_none() {
        AbilityRetargetProfile {
            mode: RetargetMode::Unknown,
            leading_det_scopes: Vec::new(),
            trailing_det_scopes: Vec::new(),
        }
    } else {
        let (has_det, has_rand, leading, trailing) = res.unwrap();
        if has_rand && !has_det {
            AbilityRetargetProfile {
                mode: RetargetMode::PureRandom,
                leading_det_scopes: Vec::new(),
                trailing_det_scopes: Vec::new(),
            }
        } else if has_det && !has_rand {
            AbilityRetargetProfile {
                mode: RetargetMode::PureDeterministic,
                leading_det_scopes: Vec::new(),
                trailing_det_scopes: Vec::new(),
            }
        } else if has_rand && has_det {
            AbilityRetargetProfile {
                mode: RetargetMode::Mixed,
                leading_det_scopes: leading,
                trailing_det_scopes: trailing,
            }
        } else {
            AbilityRetargetProfile {
                mode: RetargetMode::PureDeterministic,
                leading_det_scopes: Vec::new(),
                trailing_det_scopes: Vec::new(),
            }
        }
    };

    cache.insert(key, prof.clone());
    prof
}

fn has_random_single_retarget(
    ab_idx: &AbilityIndex,
    node: &Value,
    seen_tpls: &mut FxHashSet<String>,
) -> bool {
    match node {
        Value::Object(m) => {
            let nt = m.get("$type").and_then(Value::as_str).unwrap_or("");
            if nt == "RPG.GameCore.TargetShuffle" {
                return true;
            }
            if nt == "RPG.GameCore.IncludeTaskListTemplate" {
                let tpl_name = m.get("Name").and_then(Value::as_str).unwrap_or("");
                if !tpl_name.is_empty() && seen_tpls.insert(tpl_name.to_string()) {
                    if let Some(tpl) = ab_idx.get_global_template(tpl_name) {
                        if tpl.iter().any(|v| has_random_single_retarget(ab_idx, v, seen_tpls)) {
                            return true;
                        }
                    }
                }
            }
            if matches!(nt, "RPG.GameCore.Retarget" | "GLOABNLLLEL")
                && m.get("ByRandom").and_then(Value::as_bool).unwrap_or(false)
            {
                if let Some(mn) = m.get("MaxNumber") {
                    if let Some(mn_obj) = mn.as_object() {
                        if !mn_obj
                            .get("IsDynamic")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            let val = unwrap_excel_f64(mn_obj.get("FixedValue"), 0.0);
                            if (val - 1.0).abs() < 1e-9 {
                                return true;
                            }
                        }
                    } else if unwrap_excel_f64(Some(mn), 0.0) == 1.0 {
                        return true;
                    }
                }
            }
            m.values()
                .any(|v| has_random_single_retarget(ab_idx, v, seen_tpls))
        }
        Value::Array(a) => a
            .iter()
            .any(|v| has_random_single_retarget(ab_idx, v, seen_tpls)),
        _ => false,
    }
}

/// Insert follow-ups may target an entity previously marked by a random retarget
/// in another (passive) ability. Their own damage node then binds to
/// `AbilityTargetEntity`, so the observed target is the outcome of that earlier
/// random pick even though this ability contains no random node itself.
fn ability_has_entity_bound_damage_target(ab_idx: &AbilityIndex, ability_name: &str) -> bool {
    fn scan(node: &Value) -> bool {
        match node {
            Value::Object(m) => {
                if m.get("$type").and_then(Value::as_str)
                    == Some("RPG.GameCore.DamageByAttackProperty")
                    && m.get("TargetType")
                        .and_then(|tt| tt.get("Alias"))
                        .and_then(Value::as_str)
                        == Some("AbilityTargetEntity")
                {
                    return true;
                }
                m.values().any(scan)
            }
            Value::Array(a) => a.iter().any(scan),
            _ => false,
        }
    }
    ab_idx.get_ability(ability_name).is_some_and(scan)
}

fn collect_bounce_retarget_sets(
    loader: &mut GameDataLoader,
) -> (FxHashSet<i64>, FxHashSet<i64>) {
    let mut avatar_bounce_insert_uids = FxHashSet::default();
    let mut servant_bounce_skill_ids = FxHashSet::default();

    let _ = loader.tables.ensure_avatars();
    loader.tables.ensure_enhanced_avatars();
    let _ = loader.tables.ensure_servants();
    let _ = loader.tables.ensure_servant_skills();
    let _ = loader.ensure_ability_index();
    let Some(ab_idx) = loader.ability_index.as_ref() else {
        return (avatar_bounce_insert_uids, servant_bounce_skill_ids);
    };

    let mut avatar_ids: Vec<(i64, bool)> = Vec::new();
    if let Some(avs) = &loader.tables.avatars {
        for &aid in avs.keys() {
            avatar_ids.push((aid, false));
        }
    }
    if let Some(enh) = &loader.tables.enhanced_avatars {
        for &aid in enh.keys() {
            avatar_ids.push((aid, true));
        }
    }
    for (aid, enh) in avatar_ids {
        if avatar_bounce_insert_uids.contains(&aid) {
            continue;
        }
        let Ok(Some(av_row)) = loader.tables.get_avatar_config(aid, enh) else {
            continue;
        };
        let jp = av_row
            .get("JsonPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if jp.is_empty() {
            continue;
        }
        let Ok(cfg) = loader.tables.read_rel_json(&jp) else {
            continue;
        };
        let mut cand_abs: Vec<String> = cfg
            .get("AbilityList")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(sal) = cfg.get("SkillAbilityList").and_then(Value::as_array) {
            for item in sal {
                if let Some(al) = item.get("AbilityList").and_then(Value::as_array) {
                    cand_abs.extend(al.iter().filter_map(Value::as_str).map(str::to_string));
                }
            }
        }
        for ab_s in cand_abs {
            if !ab_s.contains("Insert") {
                continue;
            }
            if let Some(ab) = ab_idx.get_ability(&ab_s) {
                if has_random_single_retarget(ab_idx, ab, &mut FxHashSet::default()) {
                    avatar_bounce_insert_uids.insert(aid);
                    break;
                }
            }
        }
    }

    let mut sv_cfgs: Vec<(String, Vec<i64>)> = Vec::new();
    if let Some(svs) = &loader.tables.servants {
        for row in svs.values() {
            let jp = row
                .get("Config")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sids = row
                .get("SkillIDList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
                .unwrap_or_default();
            if !jp.is_empty() {
                sv_cfgs.push((jp, sids));
            }
        }
    }
    let mut sid_to_tkey: FxHashMap<i64, String> = FxHashMap::default();
    if let Some(sv_skills) = &loader.tables.servant_skills {
        for (&(sid, _), row) in sv_skills {
            if let Some(tkey) = row.get("SkillTriggerKey").and_then(Value::as_str) {
                if !tkey.is_empty() {
                    sid_to_tkey.entry(sid).or_insert_with(|| tkey.to_string());
                }
            }
        }
    }
    for (jp, sids) in sv_cfgs {
        let Ok(cfg) = loader.tables.read_rel_json(&jp) else {
            continue;
        };
        let mut passive_keys: FxHashSet<String> = FxHashSet::default();
        let mut ab_by_key: FxHashMap<String, Vec<String>> = FxHashMap::default();
        if let Some(slist) = cfg.get("SkillList").and_then(Value::as_array) {
            for sk in slist {
                let kname = sk.get("Name").and_then(Value::as_str).unwrap_or("");
                if kname.is_empty() {
                    continue;
                }
                if sk.get("UseType").and_then(Value::as_str) == Some("Passive") {
                    passive_keys.insert(kname.to_string());
                }
                if let Some(eab) = sk.get("EntryAbility").and_then(Value::as_str) {
                    if !eab.is_empty() {
                        ab_by_key
                            .entry(kname.to_string())
                            .or_default()
                            .push(eab.to_string());
                    }
                }
            }
        }
        if let Some(sal) = cfg.get("SkillAbilityList").and_then(Value::as_array) {
            for item in sal {
                let kname = item.get("Skill").and_then(Value::as_str).unwrap_or("");
                if kname.is_empty() {
                    continue;
                }
                if let Some(al) = item.get("AbilityList").and_then(Value::as_array) {
                    for ab_s in al.iter().filter_map(Value::as_str) {
                        ab_by_key
                            .entry(kname.to_string())
                            .or_default()
                            .push(ab_s.to_string());
                    }
                }
            }
        }
        let mut bounce_keys: FxHashSet<String> = FxHashSet::default();
        for (kname, ab_names) in ab_by_key {
            if passive_keys.contains(&kname) {
                continue;
            }
            for ab_s in ab_names {
                if let Some(ab) = ab_idx.get_ability(&ab_s) {
                    if has_random_single_retarget(ab_idx, ab, &mut FxHashSet::default()) {
                        bounce_keys.insert(kname);
                        break;
                    }
                }
            }
        }
        if !bounce_keys.is_empty() {
            for sid in sids {
                if let Some(tkey) = sid_to_tkey.get(&sid) {
                    if !passive_keys.contains(tkey) && bounce_keys.contains(tkey) {
                        servant_bounce_skill_ids.insert(sid);
                    }
                }
            }
        }
    }

    (avatar_bounce_insert_uids, servant_bounce_skill_ids)
}

fn target_type_is_dark_team(tt: Option<&Value>) -> bool {
    match tt {
        Some(Value::String(s)) => s.contains("DarkTeam") || s.contains("Enemy"),
        Some(Value::Object(m)) => {
            let alias = m
                .get("Alias")
                .or_else(|| m.get("TargetType"))
                .or_else(|| m.get("$type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            alias.contains("DarkTeam") || alias.contains("AllEnemy") || alias.contains("EnemyTeam")
        }
        _ => false,
    }
}

fn iter_task_dicts<'a>(node: &'a Value, out: &mut Vec<&'a serde_json::Map<String, Value>>) {
    match node {
        Value::Object(m) => {
            out.push(m);
            for v in m.values() {
                if v.is_object() || v.is_array() {
                    iter_task_dicts(v, out);
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                if v.is_object() || v.is_array() {
                    iter_task_dicts(v, out);
                }
            }
        }
        _ => {}
    }
}

fn extract_str_val(v: Option<&Value>) -> &str {
    match v {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Object(m)) => m
            .get("Value")
            .or_else(|| m.get("RawString"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        _ => "",
    }
}

pub(crate) fn infer_card_buff_oracle_observations(
    loader: &mut GameDataLoader,
    enemy_names: &FxHashSet<String>,
    player_shield_avs: &[f64],
    enemy_shield_avs: &[f64],
    v2_modifier_events: &[(f64, String, String, String, bool)],
) -> (Vec<(f64, i64)>, Vec<(f64, i64)>) {
    let _ = loader.tables.ensure_stage_tables();
    let _ = loader.ensure_ability_index();
    let mut maze_buff_key: FxHashMap<i64, String> = FxHashMap::default();
    for row in loader.tables.try_read_excel_rows("MazeBuff.json") {
        let bid = unwrap_excel_i64(row.get("ID"), 0);
        let bkey = row
            .get("InBattleBindingKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        if bid > 0 && !bkey.is_empty() {
            maze_buff_key.entry(bid).or_insert_with(|| bkey.to_string());
        }
    }

    let Some(ab_idx) = loader.ability_index.as_ref() else {
        return (Vec::new(), Vec::new());
    };

    let mut all_mod_defs: FxHashMap<String, &Value> = FxHashMap::default();
    for (mname, mdef) in &ab_idx.global_modifiers {
        all_mod_defs.insert(mname.clone(), mdef);
    }
    for ab_doc in ab_idx.abilities.values() {
        if let Some(mods) = ab_doc.get("Modifiers").and_then(Value::as_object) {
            for (mname, mdef) in mods {
                all_mod_defs.entry(mname.clone()).or_insert(mdef);
            }
        }
    }

    let mut listener_edges: FxHashMap<String, FxHashSet<String>> = FxHashMap::default();
    for mdef in all_mod_defs.values() {
        let Some(cbs) = mdef.get("_CallbackList").and_then(Value::as_array) else {
            continue;
        };
        for cb in cbs {
            if cb.get("Event").and_then(Value::as_str) != Some("OnListenModifierOnStack") {
                continue;
            }
            let mut dicts = Vec::new();
            iter_task_dicts(cb, &mut dicts);
            let mut watched = Vec::new();
            let mut added = Vec::new();
            for d in dicts {
                let dt = d.get("$type").and_then(Value::as_str).unwrap_or("");
                if dt == "RPG.GameCore.ByCheckModifierCallBackName" {
                    let mn = extract_str_val(d.get("ModifierName"));
                    if !mn.is_empty() {
                        watched.push(mn.to_string());
                    }
                } else if dt == "RPG.GameCore.AddModifier" {
                    let mn = extract_str_val(d.get("ModifierName"));
                    if !mn.is_empty() {
                        added.push(mn.to_string());
                    }
                }
            }
            for w in watched {
                listener_edges
                    .entry(w)
                    .or_default()
                    .extend(added.iter().cloned());
            }
        }
    }

    let is_shield_mod = |mdef: Option<&Value>| -> bool {
        let Some(mdef) = mdef else {
            return false;
        };
        if let Some(flags) = mdef.get("BehaviorFlagList").and_then(Value::as_array) {
            if flags.iter().any(|f| f.as_str() == Some("Shield")) {
                return true;
            }
        }
        let mut dicts = Vec::new();
        iter_task_dicts(mdef, &mut dicts);
        dicts.iter().any(|d| {
            matches!(
                d.get("$type").and_then(Value::as_str),
                Some("RPG.GameCore.InitShield" | "RPG.GameCore.AddShield")
            )
        })
    };

    let mut light_shield_ids = FxHashSet::default();
    let mut dark_shield_ids = FxHashSet::default();
    let mut mod_side_to_entries: FxHashMap<(String, &'static str), Vec<(i64, String)>> =
        FxHashMap::default();

    for (&mb_id, ab_name) in &maze_buff_key {
        let Some(ab_doc) = ab_idx.abilities.get(ab_name) else {
            continue;
        };
        let mut dicts = Vec::new();
        iter_task_dicts(ab_doc, &mut dicts);
        let mut direct_entries = Vec::new();
        for d in dicts {
            if d.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AddModifier") {
                let mn = extract_str_val(d.get("ModifierName"));
                if !mn.is_empty() {
                    direct_entries.push((mn.to_string(), target_type_is_dark_team(d.get("TargetType"))));
                }
            }
        }
        if direct_entries.is_empty() {
            continue;
        }
        let lookup_mdef = |mn: &str| -> Option<&Value> {
            ab_doc
                .get("Modifiers")
                .and_then(|m| m.get(mn))
                .or_else(|| all_mod_defs.get(mn).copied())
        };
        let mut any_dark_shield = false;
        let mut any_light_shield = false;
        let mut expanded_sides: FxHashMap<String, FxHashSet<&'static str>> = FxHashMap::default();
        let mut queue: VecDeque<(String, &'static str)> = VecDeque::new();
        for (mn, is_dark) in direct_entries {
            let side = if is_dark { "enemy" } else { "ally" };
            if is_shield_mod(lookup_mdef(&mn)) {
                if is_dark {
                    any_dark_shield = true;
                } else {
                    any_light_shield = true;
                }
            }
            if expanded_sides.entry(mn.clone()).or_default().insert(side) {
                queue.push_back((mn, side));
            }
        }
        while let Some((cur, cur_side)) = queue.pop_front() {
            if let Some(nxts) = listener_edges.get(&cur) {
                for nxt in nxts {
                    if expanded_sides.entry(nxt.clone()).or_default().insert(cur_side) {
                        queue.push_back((nxt.clone(), cur_side));
                    }
                }
            }
        }
        if any_dark_shield {
            dark_shield_ids.insert(mb_id);
        }
        if any_light_shield {
            light_shield_ids.insert(mb_id);
        }
        let base_ab = ab_name.strip_suffix("_PeakBattle").unwrap_or(ab_name);
        for (mn, sides) in expanded_sides {
            if !is_shield_mod(lookup_mdef(&mn)) {
                for side in sides {
                    mod_side_to_entries
                        .entry((mn.clone(), side))
                        .or_default()
                        .push((mb_id, base_ab.to_string()));
                }
            }
        }
    }

    let mut mod_side_to_ids: FxHashMap<(String, &'static str), Vec<i64>> = FxHashMap::default();
    for (key, entries) in mod_side_to_entries {
        let distinct_bases: FxHashSet<&str> = entries.iter().map(|(_, b)| b.as_str()).collect();
        if distinct_bases.len() == 1 {
            let mut ids: Vec<i64> = entries.into_iter().map(|(id, _)| id).collect();
            ids.sort_unstable();
            ids.dedup();
            mod_side_to_ids.insert(key, ids);
        }
    }

    let mut confirmed_light = Vec::new();
    let mut ps_avs: Vec<f64> = player_shield_avs
        .iter()
        .map(|&x| (x * 10000.0).round() / 10000.0)
        .collect();
    ps_avs.sort_by(|a, b| a.total_cmp(b));
    ps_avs.dedup();
    let mut light_ids: Vec<i64> = light_shield_ids.into_iter().collect();
    light_ids.sort_unstable();
    for a in ps_avs {
        for &lid in &light_ids {
            confirmed_light.push((a, lid));
        }
    }

    let mut observed_dark = Vec::new();
    let mut es_avs: Vec<f64> = enemy_shield_avs
        .iter()
        .map(|&x| (x * 10000.0).round() / 10000.0)
        .collect();
    es_avs.sort_by(|a, b| a.total_cmp(b));
    es_avs.dedup();
    let mut dark_ids: Vec<i64> = dark_shield_ids.into_iter().collect();
    dark_ids.sort_unstable();
    for a in es_avs {
        for &did in &dark_ids {
            observed_dark.push((a, did));
        }
    }

    if !mod_side_to_ids.is_empty() {
        let mut mod_owners_by_key: FxHashMap<(i64, String, &'static str), FxHashSet<String>> =
            FxHashMap::default();
        for (m_av, _mc, m_owner, m_name, _) in v2_modifier_events {
            if m_name.is_empty() || m_owner.is_empty() {
                continue;
            }
            let obs_side = if enemy_names.contains(m_owner) {
                "enemy"
            } else {
                "ally"
            };
            if mod_side_to_ids.contains_key(&(m_name.clone(), obs_side)) {
                let av_c = (m_av * 100.0).round() as i64;
                mod_owners_by_key
                    .entry((av_c, m_name.clone(), obs_side))
                    .or_default()
                    .insert(m_owner.clone());
            }
        }
        for ((av_c, m_name, obs_side), owners) in mod_owners_by_key {
            if owners.len() >= 2 {
                if let Some(bids) = mod_side_to_ids.get(&(m_name, obs_side)) {
                    let av_f = av_c as f64 / 100.0;
                    for &bid in bids {
                        if obs_side == "enemy" {
                            confirmed_light.push((av_f, bid));
                        } else {
                            observed_dark.push((av_f, bid));
                        }
                    }
                }
            }
        }
    }

    (confirmed_light, observed_dark)
}

/// Extract all oracles, `ReplayPlan`, `BattleSetupSpec` metadata, and GT damage ledgers from `V2BattleLog`.


pub(crate) struct RetargetAndAhaOutput {
    pub enemy_retarget_oracle: Vec<(f64, String, String, bool, bool)>,
    pub bound_followup_retarget_oracle: Vec<(f64, String, String, bool, bool)>,
    pub battle_event_retarget_oracle: Vec<(f64, String, bool)>,
    pub random_config_oracle: Vec<(f64, i32, usize, bool)>,
    pub random_chance_oracle: Vec<(f64, i32, bool)>,
    pub ally_retarget_oracle: Vec<(f64, i32, i32, bool)>,
    pub replay_aha_plan: Vec<(f64, f64, Vec<(String, String, bool)>)>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn extract_retarget_and_aha_oracles(
    loader: &mut GameDataLoader,
    log: &V2BattleLog,
    enemy_uid_map: &FxHashMap<i64, String>,
    player_uid_to_name: &FxHashMap<i64, String>,
    avatar_skill_effects: &FxHashMap<i64, String>,
    servant_skill_effects: &FxHashMap<i64, String>,
    avatar_skill_target_type: &FxHashMap<i64, String>,
    avatar_skill_trigger_keys: &FxHashMap<i64, String>,
    player_max_sp_map: &FxHashMap<i64, f64>,
    has_cycle_aha_extra_turn: bool,
    final_av_cutoff: f64,
) -> RetargetAndAhaOutput {

    // 6. Enemy retarget oracle, BattleEvent retarget oracle, Aha plan
    let (avatar_bounce_insert_uids, servant_bounce_skill_ids) = collect_bounce_retarget_sets(loader);
    let mut enemy_retarget_oracle: Vec<(f64, String, String, bool, bool)> = Vec::new();
    let mut bound_followup_retarget_oracle: Vec<(f64, String, String, bool, bool)> = Vec::new();
    let mut enemy_bounce_ab_cache: FxHashMap<String, bool> = FxHashMap::default();
    let mut entity_bound_followup_cache: FxHashMap<String, bool> = FxHashMap::default();
    let mut battle_event_retarget_oracle = Vec::new();
    let mut random_config_oracle: Vec<(f64, i32, usize, bool)> = Vec::new();
    let mut random_chance_oracle: Vec<(f64, i32, bool)> = Vec::new();
    let mut ally_retarget_oracle: Vec<(f64, i32, i32, bool)> = Vec::new();
    let mut replay_aha_plan = Vec::new();
    let mut cur_aha_idx: Option<usize> = None;
    {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        let mut profile_cache: FxHashMap<(String, String, String), AbilityRetargetProfile> =
            FxHashMap::default();

        #[derive(Clone)]
        struct RtHit {
            atk_uid: i64,
            euid: i64,
            alive_set: FxHashSet<i64>,
            ab_name: String,
            mod_name: String,
            action_id: Option<i64>,
            dtype: String,
            is_active_bounce: bool,
            attack_id: Option<i64>,
        }

        let mut last_enemy_hp: FxHashMap<i64, f64> = FxHashMap::default();
        let mut v2_enemy_formation: Option<FxHashSet<i64>> = None;
        let mut enemy_speed: FxHashMap<i64, f64> = FxHashMap::default();
        let mut enemy_delay: FxHashMap<i64, f64> = FxHashMap::default();
        let mut enemy_inactive_benched: FxHashSet<i64> = FxHashSet::default();
        let mut enemy_hp_mirror_ghosts: FxHashSet<i64> = FxHashSet::default();
        let mut enemy_direct_hit_euids: FxHashSet<i64> = FxHashSet::default();


        let round2 = |x: f64| -> f64 { (x * 100.0).round() / 100.0 };

        let mut cur_enemy_uid: Option<i64> = None;
        let mut paused_enemy_uid: Option<i64> = None;
        let mut cur_turn_is_env = false;
        let mut cur_turn_av: f64 = 0.0;
        let mut seen_turn_begin = false;
        let mut cur_use_skill_uid: i64 = 0;
        let mut bp_draw_caster_uid: i64 = 0;
        let mut bp_draw_av: f64 = 0.0;
        let mut bp_draw_cap_carry: i64 = 0;
        let mut last_special_sp_by_uid: FxHashMap<i64, f64> = FxHashMap::default();
        let mut pending_gluttony_20042_shoot: Option<(f64, i64)> = None;
        let mut neutral_last_player_hp_uid: i64 = 0;
        let mut neutral_last_enemy_burst_ts_ms: Option<f64> = None;
        let mut neutral_last_hit_player_uid: i64 = 0;
        let mut turn_start_ally_sp_owner: i64 = 0;
        let mut active_elation_insert: Option<(f64, i64, usize, f64)> = None;
        let mut aha_had_skill = false;
        let mut aha_has_skill41_dmg = false;
        let mut aha_ally_chips_any = false;
        let mut aha_last_drop_euid: Option<i64> = None;
        let mut aha_pending_hp_chip_uid: Option<i64> = None;
        let mut aha_bounce_seq: Vec<(String, String, bool)> = Vec::new();
        let mut aha_last_player_hp: FxHashMap<i64, f64> = FxHashMap::default();
        let mut aha_last_player_sp: FxHashMap<i64, f64> = FxHashMap::default();
        let mut pending_neutral_enemy_hps: Vec<(f64, i64)> = Vec::new();
        let mut neutral_enemy_hp_hits: Vec<(f64, i64)> = Vec::new();
        let mut last_enemy_max_hp_uid: i64 = 0;
        let mut pending_player_atk_av: Option<f64> = None;
        let mut pending_player_is_servant = false;
        let mut pending_player_skill_id: i64 = 0;
        let mut pending_player_skill_type = String::new();
        let mut pending_player_primary_dmg_hits: usize = 0;
        let mut pending_player_primary_euids: Vec<i64> = Vec::new();
        let mut pending_player_sp_euids: Vec<i64> = Vec::new();
        let mut pending_hit_hp_euids: Vec<i64> = Vec::new();
        let mut pending_hit_direct_euid: Option<i64> = None;
        let mut pending_hit_sp_euid: Option<i64> = None;
        let mut pending_player_elation_hits: Vec<RtHit> = Vec::new();
        let mut pre_turn_hit_euid: Option<i64> = None;
        let mut pre_turn_fua_seen_euids: FxHashMap<i64, FxHashSet<i64>> = FxHashMap::default();
        let mut pending_tie_highest_hp_euid: Option<i64> = None;
        let mut prev_wave: Option<u32> = None;

        let push_retarget_pick = |out: &mut Vec<(f64, String, String, bool, bool)>,
                                  av_r: f64,
                                  c_uid: i64,
                                  v_uid: i64,
                                  is_sv: bool| {
            let c_name = enemy_uid_map
                .get(&c_uid)
                .cloned()
                .or_else(|| player_uid_to_name.get(&c_uid).cloned())
                .unwrap_or_default();
            let v_name = enemy_uid_map.get(&v_uid).cloned().unwrap_or_default();
            if !c_name.is_empty() && !v_name.is_empty() {
                out.push((av_r, c_name, v_name, is_sv, false));
            }
        };

        let mut flush_pending = |out_retarget: &mut Vec<(f64, String, String, bool, bool)>,
                                 pending_atk_av: &mut Option<f64>,
                                 is_sv_atk: &mut bool,
                                 sk_id: &mut i64,
                                 sk_type: &mut String,
                                 pri_dmg_hits: &mut usize,
                                 pri_euids: &mut Vec<i64>,
                                 sp_euids: &mut Vec<i64>,
                                 hp_euids: &mut Vec<i64>,
                                 dir_euid: &mut Option<i64>,
                                 sp_euid: &mut Option<i64>,
                                 el_hits: &mut Vec<RtHit>| {
            if let Some(av_key) = *pending_atk_av {
                if !el_hits.is_empty() {
                    let pri: Vec<i64> = if !pri_euids.is_empty() {
                        pri_euids.clone()
                    } else {
                        sp_euids.clone()
                    };
                    let cur_sk_eff = if *is_sv_atk {
                        servant_skill_effects.get(sk_id).map(String::as_str).unwrap_or("")
                    } else {
                        avatar_skill_effects.get(sk_id).map(String::as_str).unwrap_or("")
                    };
                    let is_sv_pick = *sk_type == "Servant";
                    let mut emit_hit = |h: &RtHit| {
                        if h.alive_set.len() >= 2 {
                            push_retarget_pick(
                                out_retarget,
                                av_key,
                                h.atk_uid,
                                h.euid,
                                is_sv_pick,
                            );
                        }
                    };
                    let mut run_idx = 0usize;
                    while run_idx < el_hits.len() {
                        let r0 = &el_hits[run_idx];
                        let mut run_end = run_idx + 1;
                        while run_end < el_hits.len() {
                            let rc = &el_hits[run_end];
                            if rc.atk_uid == r0.atk_uid
                                && rc.ab_name == r0.ab_name
                                && rc.mod_name == r0.mod_name
                                && rc.action_id == r0.action_id
                                && rc.dtype == r0.dtype
                            {
                                run_end += 1;
                            } else {
                                break;
                            }
                        }
                        let seg = &el_hits[run_idx..run_end];
                        let prof = if !r0.ab_name.is_empty() || !r0.mod_name.is_empty() {
                            get_ability_retarget_profile(
                                ab_idx,
                                &r0.ab_name,
                                &r0.mod_name,
                                &r0.dtype,
                                &mut profile_cache,
                            )
                        } else {
                            AbilityRetargetProfile {
                                mode: RetargetMode::Unknown,
                                leading_det_scopes: Vec::new(),
                                trailing_det_scopes: Vec::new(),
                            }
                        };
                        match prof.mode {
                            RetargetMode::PureDeterministic => {}
                            RetargetMode::PureRandom => {
                                for h in seg {
                                    emit_hit(h);
                                }
                            }
                            RetargetMode::Mixed => {
                                let accept_repeat_wave = |wave_hits: &[RtHit],
                                                          prev_atk_id: Option<i64>,
                                                          backward: bool| -> (bool, Option<i64>) {
                                    let mut wave_id: Option<i64> = None;
                                    for h in wave_hits {
                                        if let Some(aid) = h.attack_id {
                                            if let Some(w0) = wave_id {
                                                if w0 != aid {
                                                    return (false, prev_atk_id);
                                                }
                                            } else {
                                                wave_id = Some(aid);
                                            }
                                        }
                                    }
                                    if let (Some(pid), Some(cid)) = (prev_atk_id, wave_id) {
                                        if !backward && cid > pid + 1 {
                                            return (false, prev_atk_id);
                                        }
                                        if backward && cid < pid - 1 {
                                            return (false, prev_atk_id);
                                        }
                                    }
                                    (true, wave_id)
                                };
                                let mut lo = 0usize;
                                let mut hi = seg.len();
                                for scope in &prof.leading_det_scopes {
                                    if lo >= hi {
                                        break;
                                    }
                                    let mut prev_wave_atk_id: Option<i64> = None;
                                    while lo < hi {
                                        let matched = match scope.kind {
                                            DetScopeKind::Aoe => {
                                                let alive_s = &seg[lo].alive_set;
                                                let k = alive_s.len();
                                                if k >= 1 && lo + k <= hi {
                                                    let hit_set: FxHashSet<i64> = seg[lo..lo + k].iter().map(|h| h.euid).collect();
                                                    if &hit_set == alive_s {
                                                        if scope.repeat {
                                                            let (ok, nxt) = accept_repeat_wave(&seg[lo..lo + k], prev_wave_atk_id, false);
                                                            prev_wave_atk_id = nxt;
                                                            if ok { lo += k; true } else { false }
                                                        } else {
                                                            lo += k;
                                                            true
                                                        }
                                                    } else { false }
                                                } else { false }
                                            }
                                            DetScopeKind::Blast => {
                                                let alive_s = &seg[lo].alive_set;
                                                let pri_cur: Vec<i64> = if !alive_s.is_empty() {
                                                    pri.iter().copied().filter(|e| alive_s.contains(e)).collect()
                                                } else {
                                                    pri.clone()
                                                };
                                                let n_pri = pri_cur.len();
                                                if n_pri >= 1 && lo + n_pri <= hi {
                                                    let hit_set: FxHashSet<i64> = seg[lo..lo + n_pri].iter().map(|h| h.euid).collect();
                                                    let pri_set: FxHashSet<i64> = pri_cur.into_iter().collect();
                                                    if hit_set == pri_set {
                                                        if scope.repeat {
                                                            let (ok, nxt) = accept_repeat_wave(&seg[lo..lo + n_pri], prev_wave_atk_id, false);
                                                            prev_wave_atk_id = nxt;
                                                            if ok { lo += n_pri; true } else { false }
                                                        } else {
                                                            lo += n_pri;
                                                            true
                                                        }
                                                    } else { false }
                                                } else { false }
                                            }
                                            DetScopeKind::Single if !seg[lo].is_active_bounce => {
                                                if pri.first().copied() == Some(seg[lo].euid) {
                                                    if scope.repeat {
                                                        let (ok, nxt) = accept_repeat_wave(&seg[lo..lo + 1], prev_wave_atk_id, false);
                                                        prev_wave_atk_id = nxt;
                                                        if ok { lo += 1; true } else { false }
                                                    } else {
                                                        lo += 1;
                                                        true
                                                    }
                                                } else { false }
                                            }
                                            _ => false,
                                        };
                                        if !matched || !scope.repeat {
                                            break;
                                        }
                                    }
                                }
                                for scope in prof.trailing_det_scopes.iter().rev() {
                                    if lo >= hi {
                                        break;
                                    }
                                    let mut prev_wave_atk_id: Option<i64> = None;
                                    while lo < hi {
                                        let matched = match scope.kind {
                                            DetScopeKind::Aoe => {
                                                let min_k = seg[hi - 1].alive_set.len().max(1);
                                                let mut found = false;
                                                for k_cand in min_k..=(hi - lo) {
                                                    let base_alive = &seg[hi - k_cand].alive_set;
                                                    if base_alive.len() == k_cand {
                                                        let hit_set: FxHashSet<i64> = seg[hi - k_cand..hi].iter().map(|h| h.euid).collect();
                                                        if &hit_set == base_alive {
                                                            if scope.repeat {
                                                                let (ok, nxt) = accept_repeat_wave(&seg[hi - k_cand..hi], prev_wave_atk_id, true);
                                                                prev_wave_atk_id = nxt;
                                                                if ok {
                                                                    hi -= k_cand;
                                                                    found = true;
                                                                }
                                                            } else {
                                                                hi -= k_cand;
                                                                found = true;
                                                            }
                                                            break;
                                                        }
                                                    }
                                                }
                                                found
                                            }
                                            DetScopeKind::Blast => {
                                                let alive_s = &seg[hi - 1].alive_set;
                                                let pri_cur: Vec<i64> = if !alive_s.is_empty() {
                                                    pri.iter().copied().filter(|e| alive_s.contains(e)).collect()
                                                } else {
                                                    pri.clone()
                                                };
                                                let n_pri = pri_cur.len();
                                                if n_pri >= 1 && hi >= lo + n_pri {
                                                    let hit_set: FxHashSet<i64> = seg[hi - n_pri..hi].iter().map(|h| h.euid).collect();
                                                    let pri_set: FxHashSet<i64> = pri_cur.into_iter().collect();
                                                    if hit_set == pri_set {
                                                        if scope.repeat {
                                                            let (ok, nxt) = accept_repeat_wave(&seg[hi - n_pri..hi], prev_wave_atk_id, true);
                                                            prev_wave_atk_id = nxt;
                                                            if ok { hi -= n_pri; true } else { false }
                                                        } else {
                                                            hi -= n_pri;
                                                            true
                                                        }
                                                    } else { false }
                                                } else { false }
                                            }
                                            DetScopeKind::Single if !seg[hi - 1].is_active_bounce => {
                                                if pri.first().copied() == Some(seg[hi - 1].euid) {
                                                    if scope.repeat {
                                                        let (ok, nxt) = accept_repeat_wave(&seg[hi - 1..hi], prev_wave_atk_id, true);
                                                        prev_wave_atk_id = nxt;
                                                        if ok { hi -= 1; true } else { false }
                                                    } else {
                                                        hi -= 1;
                                                        true
                                                    }
                                                } else { false }
                                            }
                                            _ => false,
                                        };
                                        if !matched || !scope.repeat {
                                            break;
                                        }
                                    }
                                }
                                for h in &seg[lo..hi] {
                                    emit_hit(h);
                                }
                            }
                            RetargetMode::Unknown => {
                                let first_alive = &seg[0].alive_set;
                                let hit_set: FxHashSet<i64> = seg.iter().map(|h| h.euid).collect();
                                if cur_sk_eff != "Bounce"
                                    && first_alive.len() >= 2
                                    && seg.len() == first_alive.len()
                                    && &hit_set == first_alive
                                {
                                    // AoE skip
                                } else {
                                    for h in seg {
                                        emit_hit(h);
                                    }
                                }
                            }
                        }
                        run_idx = run_end;
                    }
                }
            }
            *pending_atk_av = None;
            *is_sv_atk = false;
            *sk_id = 0;
            sk_type.clear();
            *pri_dmg_hits = 0;
            pri_euids.clear();
            sp_euids.clear();
            hp_euids.clear();
            *dir_euid = None;
            *sp_euid = None;
            el_hits.clear();
        };

        let mut ti = 0usize;
        let mut si = 0usize;
        let mut di = 0usize;
        let mut sci = 0usize;
        let mut ei = 0usize;
        let mut fi = 0usize;
        loop {
            let nt = log.turns.get(ti).map(|x| x.seq).unwrap_or(u64::MAX);
            let ns = log.skill_uses.get(si).map(|x| x.seq).unwrap_or(u64::MAX);
            let nd = log.damages.get(di).map(|x| x.seq).unwrap_or(u64::MAX);
            let nsc = log.stat_changes.get(sci).map(|x| x.seq).unwrap_or(u64::MAX);
            let ne = log.enemy_spawns.get(ei).map(|x| x.seq).unwrap_or(u64::MAX);
            let nf = log.team_formations.get(fi).map(|x| x.seq).unwrap_or(u64::MAX);
            let m = nt.min(ns).min(nd).min(nsc).min(ne).min(nf);
            if m == u64::MAX {
                break;
            }
            if m == nf {
                let tf = &log.team_formations[fi];
                fi += 1;
                if tf.team == "Enemy" {
                    v2_enemy_formation = Some(tf.entity_uids.iter().copied().collect());
                }
            } else if m == ne {
                let sp = &log.enemy_spawns[ei];
                ei += 1;
                if sp.uid > 0 {
                    if let Some(ref mut fset) = v2_enemy_formation {
                        fset.insert(sp.uid);
                    }
                    if sp.is_mid_battle_summon {
                        enemy_hp_mirror_ghosts.remove(&sp.uid);
                        enemy_direct_hit_euids.remove(&sp.uid);
                    }
                    if let Some(&chp) = sp.base_stats.get("CurrentHP") {
                        last_enemy_hp.insert(sp.uid, chp);
                    }
                }
            } else if m == nt {
                let t = &log.turns[ti];
                ti += 1;
                if prev_wave.is_some_and(|w| w != t.wave) {
                    if let Some((e_av, e_uid, e_br, _)) = active_elation_insert.take() {
                        random_chance_oracle.push((e_av, e_uid as i32, false));
                        random_config_oracle.push((e_av, e_uid as i32, e_br, false));
                    }
                    flush_pending(
                        &mut enemy_retarget_oracle,
                        &mut pending_player_atk_av,
                        &mut pending_player_is_servant,
                        &mut pending_player_skill_id,
                        &mut pending_player_skill_type,
                        &mut pending_player_primary_dmg_hits,
                        &mut pending_player_primary_euids,
                        &mut pending_player_sp_euids,
                        &mut pending_hit_hp_euids,
                        &mut pending_hit_direct_euid,
                        &mut pending_hit_sp_euid,
                        &mut pending_player_elation_hits,
                    );
                }
                prev_wave = Some(t.wave);
                if bp_draw_caster_uid > 0 && bp_draw_cap_carry > 0 {
                    let tot = bp_draw_cap_carry;
                    bp_draw_cap_carry = 0;
                    if is_bp_draw_delta(tot) {
                        random_config_oracle.push((
                            bp_draw_av,
                            bp_draw_caster_uid as i32,
                            if tot >= 2 { 0 } else { 1 },
                            false,
                        ));
                    }
                }
                if let Some((g_av, g_euid)) = pending_gluttony_20042_shoot.take() {
                    random_config_oracle.push((g_av, g_euid as i32, 1, false));
                }
                if let Some((e_av, e_uid, e_br, _)) = active_elation_insert.take() {
                    random_chance_oracle.push((e_av, e_uid as i32, false));
                    random_config_oracle.push((e_av, e_uid as i32, e_br, false));
                }
                flush_pending(
                    &mut enemy_retarget_oracle,
                    &mut pending_player_atk_av,
                    &mut pending_player_is_servant,
                    &mut pending_player_skill_id,
                    &mut pending_player_skill_type,
                    &mut pending_player_primary_dmg_hits,
                    &mut pending_player_primary_euids,
                    &mut pending_player_sp_euids,
                    &mut pending_hit_hp_euids,
                    &mut pending_hit_direct_euid,
                    &mut pending_hit_sp_euid,
                    &mut pending_player_elation_hits,
                );
                if cur_turn_is_env && !aha_had_skill && (aha_ally_chips_any || aha_has_skill41_dmg) {
                    let flp = if has_cycle_aha_extra_turn && cur_turn_av >= 149.95 {
                        let rem = (cur_turn_av - 150.0) % 100.0;
                        if rem.abs() <= 0.05 || (rem - 100.0).abs() <= 0.05 {
                            20.0
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    let av_r = (cur_turn_av * 1e6).round() / 1e6;
                    replay_aha_plan.push((av_r, flp, std::mem::take(&mut aha_bounce_seq)));
                }
                aha_had_skill = false;
                aha_has_skill41_dmg = false;
                aha_ally_chips_any = false;
                aha_last_drop_euid = None;
                aha_pending_hp_chip_uid = None;
                aha_bounce_seq.clear();
                if !pending_neutral_enemy_hps.is_empty() {
                    neutral_enemy_hp_hits.extend(pending_neutral_enemy_hps.drain(..));
                }
                last_enemy_max_hp_uid = 0;
                pre_turn_fua_seen_euids.clear();
                seen_turn_begin = true;
                cur_use_skill_uid = 0;
                neutral_last_player_hp_uid = 0;
                neutral_last_enemy_burst_ts_ms = None;
                neutral_last_hit_player_uid = 0;
                turn_start_ally_sp_owner = if !t.is_env && t.owner_team == "Player" && t.owner_uid > 0 {
                    t.owner_uid
                } else {
                    0
                };
                cur_turn_is_env = t.is_env;
                cur_turn_av = t.av;
                cur_enemy_uid = if !t.is_env && t.owner_team == "Enemy" && t.owner_uid > 0 {
                    Some(t.owner_uid)
                } else {
                    None
                };
                paused_enemy_uid = None;
                if t.av > final_av_cutoff {
                    cur_aha_idx = None;
                    cur_turn_is_env = false;
                    continue;
                }
                if t.owner_name == "阿哈" || t.owner_uid == 70001 {
                    let flp = if has_cycle_aha_extra_turn && t.av >= 149.95 {
                        let rem = (t.av - 150.0) % 100.0;
                        if rem.abs() <= 0.05 || (rem - 100.0).abs() <= 0.05 {
                            20.0
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    cur_aha_idx = Some(replay_aha_plan.len());
                    replay_aha_plan.push((t.av, flp, Vec::new()));
                } else {
                    cur_aha_idx = None;
                }
            } else if m == ns {
                let s = &log.skill_uses[si];
                si += 1;
                aha_last_drop_euid = None;
                if !s.battle_started || s.av > final_av_cutoff {
                    continue;
                }
                if matches!(s.skill_type.as_str(), "Maze" | "MazeNormal") {
                    continue;
                }
                if bp_draw_caster_uid > 0 && bp_draw_cap_carry > 0 {
                    let tot = bp_draw_cap_carry;
                    bp_draw_cap_carry = 0;
                    if is_bp_draw_delta(tot) {
                        random_config_oracle.push((
                            bp_draw_av,
                            bp_draw_caster_uid as i32,
                            if tot >= 2 { 0 } else { 1 },
                            false,
                        ));
                    }
                }
                if let Some((g_av, g_euid)) = pending_gluttony_20042_shoot.take() {
                    random_config_oracle.push((g_av, g_euid as i32, 1, false));
                }
                if let Some((e_av, e_uid, e_br, _)) = active_elation_insert.take() {
                    random_chance_oracle.push((e_av, e_uid as i32, false));
                    random_config_oracle.push((e_av, e_uid as i32, e_br, false));
                }
                flush_pending(
                    &mut enemy_retarget_oracle,
                    &mut pending_player_atk_av,
                    &mut pending_player_is_servant,
                    &mut pending_player_skill_id,
                    &mut pending_player_skill_type,
                    &mut pending_player_primary_dmg_hits,
                    &mut pending_player_primary_euids,
                    &mut pending_player_sp_euids,
                    &mut pending_hit_hp_euids,
                    &mut pending_hit_direct_euid,
                    &mut pending_hit_sp_euid,
                    &mut pending_player_elation_hits,
                );
                cur_use_skill_uid = if s.actor_team == "Player" && s.actor_uid > 0 {
                    s.actor_uid
                } else {
                    0
                };
                if s.actor_uid == 0 && s.skill_config_id == 2004201 {
                    if let Some(ref st) = s.selected_target {
                        if st.team == "Enemy" && st.uid > 0 {
                            pending_gluttony_20042_shoot = Some((round2(s.av), st.uid));
                        }
                    }
                }
                if cur_turn_is_env {
                    if !aha_had_skill && (aha_ally_chips_any || aha_has_skill41_dmg) {
                        let flp = if has_cycle_aha_extra_turn && cur_turn_av >= 149.95 {
                            let rem = (cur_turn_av - 150.0) % 100.0;
                            if rem.abs() <= 0.05 || (rem - 100.0).abs() <= 0.05 {
                                20.0
                            } else {
                                0.0
                            }
                        } else {
                            0.0
                        };
                        let av_r = (cur_turn_av * 1e6).round() / 1e6;
                        replay_aha_plan.push((av_r, flp, std::mem::take(&mut aha_bounce_seq)));
                        aha_has_skill41_dmg = false;
                        aha_ally_chips_any = false;
                        aha_last_drop_euid = None;
                        aha_pending_hp_chip_uid = None;
                        aha_bounce_seq.clear();
                    }
                    aha_had_skill = true;
                }
                if s.actor_team == "Player" {
                    if let Some(ce) = cur_enemy_uid.take() {
                        paused_enemy_uid = Some(ce);
                    }
                    if !pending_neutral_enemy_hps.is_empty() {
                        neutral_enemy_hp_hits.extend(pending_neutral_enemy_hps.drain(..));
                    }
                    last_enemy_max_hp_uid = 0;
                    pre_turn_fua_seen_euids.clear();
                    turn_start_ally_sp_owner = 0;
                    neutral_last_hit_player_uid = 0;
                    cur_turn_is_env = false;
                    let is_be = matches!(
                        s.caster_entity_type.as_str(),
                        "BattleEvent" | "LevelEntity"
                    );
                    if !is_be {
                        if s.skill_type == "BPSkill" && s.actor_uid > 0 {
                            bp_draw_caster_uid = s.actor_uid;
                            bp_draw_av = round2(s.av);
                        } else {
                            bp_draw_caster_uid = 0;
                        }
                        if matches!(
                            s.skill_type.as_str(),
                            "Normal" | "BPSkill" | "Ultra" | "Servant"
                        ) && s.actor_uid > 0
                        {
                            if let Some(tkey) = avatar_skill_trigger_keys.get(&s.skill_config_id) {
                                let br_opt = match tkey.as_str() {
                                    "Skill12" => Some(0usize),
                                    "Skill13" => Some(1usize),
                                    "Skill14" => Some(2usize),
                                    _ => None,
                                };
                                if let Some(br) = br_opt {
                                    random_config_oracle.push((
                                        round2(s.av),
                                        s.actor_uid as i32,
                                        br,
                                        false,
                                    ));
                                }
                            }
                        }
                    }
                    if !is_be
                        && matches!(
                            s.skill_type.as_str(),
                            "Normal" | "BPSkill" | "Ultra" | "Servant" | "ElationDamage"
                        )
                    {
                        pending_player_atk_av = Some((s.av * 100.0).round() / 100.0);
                        pending_player_is_servant = s.skill_type == "Servant";
                        pending_player_skill_id = s.skill_config_id;
                        pending_player_skill_type = s.skill_type.clone();
                    }
                } else if s.actor_team == "Enemy" {
                    if cur_enemy_uid.is_none() && paused_enemy_uid == Some(s.actor_uid) {
                        cur_enemy_uid = paused_enemy_uid.take();
                    }
                }
            } else if m == nd {
                let d = &log.damages[di];
                di += 1;
                aha_last_drop_euid = None;
                if !d.battle_started || d.av > final_av_cutoff {
                    continue;
                }
                if d.ability_name == "Monster_W5_Gluttony_00_Skill06_Phase02" && d.attacker_uid > 0 {
                    random_config_oracle.push((
                        round2(d.av),
                        d.attacker_uid as i32,
                        if d.target_team == "Player" { 0 } else { 1 },
                        false,
                    ));
                } else if d.ability_name == "BattleEvent_Monster_W5_Gluttony_00_Part2_SelectShoot"
                    && d.target_uid > 0
                {
                    pending_gluttony_20042_shoot = None;
                    random_config_oracle.push((round2(d.av), d.target_uid as i32, 0, false));
                }
                if let Some(ai) = cur_aha_idx {
                    if d.target_team == "Enemy" {
                        let vname = enemy_uid_map
                            .get(&d.target_uid)
                            .cloned()
                            .unwrap_or_else(|| d.target_name.clone());
                        replay_aha_plan[ai].2.push(("dark".to_string(), vname, false));
                        continue;
                    }
                }
                if d.attacker_entity_type == "BattleEvent" {
                    if d.ability_name.starts_with("BattleEventAbility_Elation_00_Skill41")
                        && cur_turn_is_env
                        && !aha_had_skill
                    {
                        aha_has_skill41_dmg = true;
                    }
                    if d.target_team == "Enemy" {
                        let vname = enemy_uid_map
                            .get(&d.target_uid)
                            .cloned()
                            .unwrap_or_else(|| d.target_name.clone());
                        let av_r = (d.av * 100.0).round() / 100.0;
                        battle_event_retarget_oracle.push((av_r, vname, false));
                    }
                    continue;
                }
                if d.attacker_team == "Player"
                    && d.target_team == "Enemy"
                    && d.dmg_type == "Follow-Up"
                    && d.attacker_uid > 0
                {
                    let is_bound = *entity_bound_followup_cache
                        .entry(d.ability_name.clone())
                        .or_insert_with(|| {
                            ability_has_entity_bound_damage_target(ab_idx, &d.ability_name)
                        });
                    if is_bound {
                        let av_r = (d.av * 100.0).round() / 100.0;
                        let target_uid = d.target_uid;
                        push_retarget_pick(
                            &mut bound_followup_retarget_oracle,
                            av_r,
                            d.attacker_uid,
                            target_uid,
                            false,
                        );
                    }
                }
                if d.attacker_team == "Enemy" {
                    if cur_enemy_uid.is_none() && paused_enemy_uid == Some(d.attacker_uid) {
                        cur_enemy_uid = paused_enemy_uid.take();
                    }
                    if d.target_team == "Player"
                        && d.attacker_uid > 0
                        && !d.ability_name.is_empty()
                    {
                        let is_bounce = *enemy_bounce_ab_cache
                            .entry(d.ability_name.clone())
                            .or_insert_with(|| {
                                ab_idx
                                    .get_ability(&d.ability_name)
                                    .is_some_and(|ab| {
                                        let mut seen_tpls = FxHashSet::default();
                                        has_random_single_retarget(ab_idx, ab, &mut seen_tpls)
                                    })
                            });
                        if is_bounce {
                            if let Some(c_name) = enemy_uid_map.get(&d.attacker_uid) {
                                let v_name = player_uid_to_name
                                    .get(&d.target_uid)
                                    .cloned()
                                    .unwrap_or_else(|| d.target_name.clone());
                                if !c_name.is_empty() && !v_name.is_empty() {
                                    enemy_retarget_oracle.push((
                                        round2(d.av),
                                        c_name.clone(),
                                        v_name,
                                        false,
                                        false,
                                    ));
                                }
                            }
                        }
                    }
                }
                if d.attacker_team != "Enemy" && d.attacker_team != "Neutral" {
                    pending_neutral_enemy_hps.clear();
                    if seen_turn_begin
                        && d.attacker_team == "Player"
                        && d.dmg_type == "Elation"
                        && d.attacker_uid > 0
                        && d.attacker_uid != cur_use_skill_uid
                    {
                        let br_opt = if d.ability_name.ends_with("_Item1_Phase02") {
                            Some(0usize)
                        } else if d.ability_name.ends_with("_Item2_Phase02") {
                            Some(1usize)
                        } else if d.ability_name.ends_with("_Item3_Phase02") {
                            Some(2usize)
                        } else {
                            None
                        };
                        if let Some(br) = br_opt {
                            let av_ins = round2(d.av);
                            let t_ms = d.time_ms.unwrap_or(0.0);
                            let coalesce = match active_elation_insert {
                                Some((prev_av, prev_uid, prev_br, prev_ms)) => {
                                    prev_uid == d.attacker_uid
                                        && prev_br == br
                                        && (av_ins - prev_av).abs() <= 0.05
                                        && (t_ms - prev_ms) >= 0.0
                                        && (t_ms - prev_ms) <= 250.0
                                }
                                None => false,
                            };
                            if coalesce {
                                if let Some((prev_av, prev_uid, prev_br, _)) = active_elation_insert {
                                    active_elation_insert = Some((prev_av, prev_uid, prev_br, t_ms));
                                }
                            } else {
                                if let Some((e_av, e_uid, e_br, _)) = active_elation_insert.take() {
                                    random_chance_oracle.push((e_av, e_uid as i32, false));
                                    random_config_oracle.push((e_av, e_uid as i32, e_br, false));
                                }
                                active_elation_insert = Some((av_ins, d.attacker_uid, br, t_ms));
                            }
                        }
                    }
                    if pending_player_atk_av.is_some() {
                        if matches!(
                            d.dmg_type.as_str(),
                            "Basic" | "Normal" | "Skill" | "BPSkill" | "Ultimate" | "Ultra"
                        ) {
                            pending_player_primary_dmg_hits += 1;
                            if bp_draw_caster_uid > 0 && bp_draw_cap_carry > 0 {
                                let tot = bp_draw_cap_carry;
                                bp_draw_cap_carry = 0;
                                if is_bp_draw_delta(tot) {
                                    random_config_oracle.push((
                                        bp_draw_av,
                                        bp_draw_caster_uid as i32,
                                        if tot >= 2 { 0 } else { 1 },
                                        false,
                                    ));
                                }
                            }
                            bp_draw_caster_uid = 0;
                        }
                        if pending_hit_hp_euids.len() >= 2 {
                            let mut ref_u = pending_hit_direct_euid;
                            if ref_u.is_none() {
                                let active_cands: Vec<i64> = pending_hit_hp_euids
                                    .iter()
                                    .copied()
                                    .filter(|u| {
                                        !enemy_hp_mirror_ghosts.contains(u)
                                            && (!enemy_inactive_benched.contains(u)
                                                || enemy_direct_hit_euids.contains(u))
                                    })
                                    .collect();
                                if active_cands.len() == 1 {
                                    ref_u = Some(active_cands[0]);
                                }
                            }
                            if let Some(ru) = ref_u {
                                if let Some(&ref_hp) = last_enemy_hp.get(&ru) {
                                    for &sib in &pending_hit_hp_euids {
                                        if sib != ru
                                            && enemy_inactive_benched.contains(&sib)
                                            && !enemy_direct_hit_euids.contains(&sib)
                                            && (last_enemy_hp.get(&sib).copied().unwrap_or(-1.0) - ref_hp).abs() <= 1.0
                                        {
                                            enemy_hp_mirror_ghosts.insert(sib);
                                        }
                                    }
                                }
                            }
                        }
                        let v2_tgt_euid = if d.target_team == "Enemy" && d.target_uid > 0 {
                            Some(d.target_uid)
                        } else {
                            None
                        };
                        let non_ghost: Vec<i64> = if !enemy_hp_mirror_ghosts.is_empty() {
                            pending_hit_hp_euids
                                .iter()
                                .copied()
                                .filter(|u| !enemy_hp_mirror_ghosts.contains(u))
                                .collect()
                        } else {
                            pending_hit_hp_euids.clone()
                        };
                        let confirmed_euid = v2_tgt_euid.or(pending_hit_direct_euid).or_else(|| {
                            if non_ghost.len() == 1 {
                                Some(non_ghost[0])
                            } else if pending_hit_hp_euids.len() == 1 {
                                Some(pending_hit_hp_euids[0])
                            } else {
                                None
                            }
                        });
                        if let Some(ce) = confirmed_euid {
                            enemy_hp_mirror_ghosts.remove(&ce);
                            if v2_tgt_euid == Some(ce)
                                || pending_hit_direct_euid == Some(ce)
                                || non_ghost.len() == 1
                            {
                                enemy_direct_hit_euids.insert(ce);
                            }
                            if matches!(
                                d.dmg_type.as_str(),
                                "Basic" | "Normal" | "Skill" | "BPSkill" | "Ultimate" | "Ultra"
                            ) && !pending_player_primary_euids.contains(&ce)
                            {
                                pending_player_primary_euids.push(ce);
                            }
                            let sk_eff = avatar_skill_effects
                                .get(&pending_player_skill_id)
                                .map(String::as_str)
                                .unwrap_or("");
                            let sk_tt = avatar_skill_target_type
                                .get(&pending_player_skill_id)
                                .map(String::as_str)
                                .unwrap_or("");
                            let is_active_bounce = matches!(
                                d.dmg_type.as_str(),
                                "Basic" | "Normal" | "Skill" | "BPSkill" | "Ultimate" | "Ultra"
                            ) && sk_eff == "Bounce"
                                && (pending_player_primary_dmg_hits >= 2 || sk_tt != "EnemySelect");
                            if d.attacker_team == "Player"
                                && (matches!(d.dmg_type.as_str(), "Elation" | "Follow-Up")
                                    || (d.dmg_type == "Servant"
                                        && servant_bounce_skill_ids.contains(&pending_player_skill_id))
                                    || is_active_bounce)
                            {
                                let mut alive_set: FxHashSet<i64> = last_enemy_hp
                                    .iter()
                                    .filter_map(|(&u, &hp)| {
                                        if hp > 0.0
                                            && !enemy_hp_mirror_ghosts.contains(&u)
                                            && v2_enemy_formation
                                                .as_ref()
                                                .is_none_or(|f| f.contains(&u))
                                        {
                                            Some(u)
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                alive_set.insert(ce);
                                pending_player_elation_hits.push(RtHit {
                                    atk_uid: d.attacker_uid,
                                    euid: ce,
                                    alive_set,
                                    ab_name: d.ability_name.clone(),
                                    mod_name: d.modifier_name.clone(),
                                    action_id: if d.action_id != 0 { Some(d.action_id) } else { None },
                                    dtype: d.dmg_type.clone(),
                                    is_active_bounce,
                                    attack_id: if d.attack_id != 0 { Some(d.attack_id) } else { None },
                                });
                            }
                        }
                        if confirmed_euid.is_some()
                            && !matches!(d.dmg_type.as_str(), "Break" | "Additional" | "True")
                        {
                            if let Some(sp_u) = pending_hit_sp_euid {
                                if d.dmg_type != "Follow-Up" && !pending_player_sp_euids.contains(&sp_u) {
                                    pending_player_sp_euids.push(sp_u);
                                }
                            }
                        }
                        if d.dmg_type != "Break" {
                            pending_hit_hp_euids.clear();
                            pending_hit_direct_euid = None;
                            pending_hit_sp_euid = None;
                        }
                    } else if d.dmg_type == "Follow-Up"
                        && d.attacker_team == "Player"
                        && pre_turn_hit_euid.is_some()
                    {
                        let hit_euid = pre_turn_hit_euid.unwrap();
                        pre_turn_hit_euid = None;
                        let av_r = (d.av * 100.0).round() / 100.0;
                        if avatar_bounce_insert_uids.contains(&d.attacker_uid) {
                            push_retarget_pick(&mut enemy_retarget_oracle, av_r, d.attacker_uid, hit_euid, false);
                        } else if d.attacker_uid > 0 {
                            let seen_set = pre_turn_fua_seen_euids.entry(d.attacker_uid).or_default();
                            if seen_set.contains(&hit_euid) && seen_set.len() >= 2 {
                                push_retarget_pick(&mut enemy_retarget_oracle, av_r, d.attacker_uid, hit_euid, false);
                            } else {
                                seen_set.insert(hit_euid);
                            }
                        }
                    }
                    if d.attacker_team == "Player" && d.attacker_uid > 0 && d.dmg_type == "Additional" {
                        let av_r = (d.av * 100.0).round() / 100.0;
                        if let Some(tie_u) = pending_tie_highest_hp_euid.take() {
                            let c_name = player_uid_to_name.get(&d.attacker_uid).cloned().unwrap_or_default();
                            let v_name = enemy_uid_map.get(&tie_u).cloned().unwrap_or_default();
                            if !c_name.is_empty() && !v_name.is_empty() {
                                let already = enemy_retarget_oracle.iter().any(|x| {
                                    (x.0 - av_r).abs() < 1e-6 && x.1 == c_name && x.2 == v_name
                                });
                                if !already {
                                    enemy_retarget_oracle.push((av_r, c_name, v_name, false, false));
                                }
                            }
                        } else if !last_enemy_hp.is_empty() && d.target_team == "Enemy" && d.target_uid > 0 {
                            let alive_hps: FxHashMap<i64, f64> = last_enemy_hp
                                .iter()
                                .filter(|&(&u, &hp)| {
                                    hp > 0.0
                                        && v2_enemy_formation
                                            .as_ref()
                                            .is_none_or(|f| f.contains(&u))
                                })
                                .map(|(&u, &hp)| (u, hp))
                                .collect();
                            if let Some(&thp) = alive_hps.get(&d.target_uid) {
                                if alive_hps.len() >= 2 {
                                    let max_hp = alive_hps.values().copied().fold(0.0_f64, f64::max);
                                    let tie_cnt = alive_hps.values().filter(|&&v| (v - max_hp).abs() <= 1.0).count();
                                    if thp >= max_hp - 1.0 && tie_cnt >= 2 {
                                        let c_name = player_uid_to_name.get(&d.attacker_uid).cloned().unwrap_or_default();
                                        let v_name = enemy_uid_map.get(&d.target_uid).cloned().unwrap_or_default();
                                        if !c_name.is_empty() && !v_name.is_empty() {
                                            let already = enemy_retarget_oracle.iter().any(|x| {
                                                (x.0 - av_r).abs() < 1e-6 && x.1 == c_name && x.2 == v_name
                                            });
                                            if !already {
                                                enemy_retarget_oracle.push((av_r, c_name, v_name, false, false));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                let sc = &log.stat_changes[sci];
                sci += 1;
                if !(sc.entity.team == "Enemy" && sc.prop_type == "CurrentHP") {
                    aha_last_drop_euid = None;
                }
                if !sc.battle_started {
                    if sc.entity.team == "Enemy" && sc.entity.uid > 0 && sc.prop_type == "CurrentHP" {
                        last_enemy_hp.insert(sc.entity.uid, sc.prop_value);
                    } else if sc.entity.team == "Player" && sc.entity.uid > 0 {
                        match sc.prop_type.as_str() {
                            "MaxHP" => {
                                aha_last_player_hp.entry(sc.entity.uid).or_insert(sc.prop_value);
                            }
                            "CurrentHP" => {
                                aha_last_player_hp.insert(sc.entity.uid, sc.prop_value);
                            }
                            "CurrentSP" => {
                                aha_last_player_sp.insert(sc.entity.uid, sc.prop_value.max(0.0));
                            }
                            "CurrentSpecialSP" => {
                                last_special_sp_by_uid.insert(sc.entity.uid, sc.prop_value);
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                if sc.av > final_av_cutoff {
                    continue;
                }
                if sc.entity.team == "Enemy" && sc.entity.uid > 0 {
                    let uid = sc.entity.uid;
                    let val = sc.prop_value;
                    match sc.prop_type.as_str() {
                        "MaxHP" => {
                            last_enemy_max_hp_uid = uid;
                        }
                        "Speed" => {
                            last_enemy_max_hp_uid = 0;
                            enemy_speed.insert(uid, val);
                            if val > 1e-6 {
                                enemy_inactive_benched.remove(&uid);
                                enemy_hp_mirror_ghosts.remove(&uid);
                            } else if enemy_delay.get(&uid).copied().unwrap_or(0.0) >= 9e11 {
                                enemy_inactive_benched.insert(uid);
                            }
                        }
                        "ActionDelay" => {
                            last_enemy_max_hp_uid = 0;
                            enemy_delay.insert(uid, val);
                            if (0.0..1e9).contains(&val) {
                                enemy_inactive_benched.remove(&uid);
                                enemy_hp_mirror_ghosts.remove(&uid);
                            } else if val >= 9e11 && enemy_speed.get(&uid).copied().unwrap_or(-1.0) == 0.0 {
                                enemy_inactive_benched.insert(uid);
                            }
                        }
                        "CurrentStance" => {
                            last_enemy_max_hp_uid = 0;
                            if pending_player_atk_av.is_some() && !pending_hit_hp_euids.is_empty() {
                                pending_hit_direct_euid = Some(uid);
                            }
                        }
                        "CurrentSP" => {
                            last_enemy_max_hp_uid = 0;
                            if pending_player_atk_av.is_some() && !pending_hit_hp_euids.is_empty() && val > 0.0 {
                                pending_hit_direct_euid = Some(uid);
                                pending_hit_sp_euid = Some(uid);
                            } else if pending_player_atk_av.is_none()
                                && cur_turn_is_env
                                && val > 0.0
                                && neutral_last_hit_player_uid > 0
                            {
                                ally_retarget_oracle.push((
                                    round2(sc.av),
                                    uid as i32,
                                    neutral_last_hit_player_uid as i32,
                                    false,
                                ));
                                neutral_last_hit_player_uid = 0;
                            }
                        }
                        "CurrentHP" => {
                            let prev = last_enemy_hp.get(&uid).copied();
                            if cur_turn_is_env && prev.is_some_and(|p| (val - p).abs() <= 1e-3) {
                                let should_emit = match (neutral_last_enemy_burst_ts_ms, sc.time_ms) {
                                    (None, _) => true,
                                    (Some(pt), Some(ct)) => ct - pt >= 15.0,
                                    _ => true,
                                };
                                if should_emit {
                                    random_config_oracle.push((round2(sc.av), 70001, 1, false));
                                }
                                neutral_last_enemy_burst_ts_ms = sc.time_ms;
                            }
                            let is_hp_drop = prev.is_some_and(|p| val < p - 1.0 || (p > 1e-3 && val <= 1e-3));
                            if uid == last_enemy_max_hp_uid {
                                last_enemy_max_hp_uid = 0;
                            } else {
                                last_enemy_max_hp_uid = 0;
                                if cur_enemy_uid.is_none() && is_hp_drop {
                                    pending_neutral_enemy_hps.push(((sc.av * 100.0).round() / 100.0, uid));
                                }
                            }
                            if val <= 0.0 {
                                enemy_direct_hit_euids.remove(&uid);
                            }
                            if is_hp_drop {
                                let p = prev.unwrap();
                                let max_cur = last_enemy_hp.values().copied().fold(0.0_f64, f64::max);
                                let tie_cnt = last_enemy_hp.values().filter(|&&v| (v - p).abs() < 1.0).count();
                                if p >= max_cur - 1.0 && tie_cnt >= 2 {
                                    pending_tie_highest_hp_euid = Some(uid);
                                } else {
                                    pending_tie_highest_hp_euid = None;
                                }
                            }
                            if cur_turn_is_env && !aha_had_skill {
                                if let Some(p) = prev {
                                    if val < p - 1.0 {
                                        let dmg = p - val;
                                        if dmg < 500_000.0 && aha_bounce_seq.len() < 10 {
                                            if let Some(nm) = enemy_uid_map.get(&uid) {
                                                aha_bounce_seq.push(("dark".to_string(), nm.clone(), false));
                                            }
                                            aha_pending_hp_chip_uid = None;
                                        }
                                        aha_last_drop_euid = Some(uid);
                                    } else if (val - p).abs() <= 1.0 && val > 1e-3 {
                                        if aha_last_drop_euid == Some(uid) && (val - p).abs() <= 1e-3 {
                                            aha_last_drop_euid = None;
                                        } else {
                                            if aha_bounce_seq.len() < 10 {
                                                if let Some(nm) = enemy_uid_map.get(&uid) {
                                                    aha_bounce_seq.push(("dark".to_string(), nm.clone(), false));
                                                }
                                                aha_pending_hp_chip_uid = None;
                                            }
                                            aha_last_drop_euid = None;
                                        }
                                    } else {
                                        aha_last_drop_euid = None;
                                    }
                                }
                            }
                            let hp_locked_hit = prev.is_some_and(|p| (val - p).abs() <= 1.0 && val > 1e-3);
                            if pending_player_atk_av.is_some() && (prev.is_none() || is_hp_drop || hp_locked_hit) {
                                if !pending_hit_hp_euids.contains(&uid) {
                                    pending_hit_hp_euids.push(uid);
                                }
                            } else {
                                if pending_player_atk_av.is_none() && (prev.is_none() || is_hp_drop || hp_locked_hit) {
                                    pre_turn_hit_euid = Some(uid);
                                }
                                if let Some(ce_uid) = cur_enemy_uid {
                                    if uid != ce_uid && prev.is_some_and(|p| p > 0.0) && val <= 0.0 {
                                        let av_r = (sc.av * 100.0).round() / 100.0;
                                        push_retarget_pick(&mut enemy_retarget_oracle, av_r, ce_uid, uid, false);
                                    }
                                }
                            }
                            last_enemy_hp.insert(uid, val);
                        }
                        _ => {
                            last_enemy_max_hp_uid = 0;
                        }
                    }
                } else if sc.entity.team == "Player" && sc.entity.uid > 0 {
                    let uid = sc.entity.uid;
                    let val = sc.prop_value;
                    match sc.prop_type.as_str() {
                        "MaxHP" => {
                            aha_last_player_hp.entry(uid).or_insert(val);
                        }
                        "CurrentHP" => {
                            let prev = aha_last_player_hp.get(&uid).copied();
                            if cur_turn_is_env {
                                if prev.is_some_and(|p| (val - p).abs() <= 1e-3) {
                                    neutral_last_player_hp_uid = uid;
                                    neutral_last_enemy_burst_ts_ms = None;
                                }
                                if prev.is_none_or(|p| val <= p + 1e-3) {
                                    neutral_last_hit_player_uid = uid;
                                }
                            }
                            if cur_enemy_uid.is_none() && cur_turn_is_env && !aha_had_skill {
                                if let Some(p) = prev {
                                    let delta = p - val;
                                    if (0.05..=10.0).contains(&delta) {
                                        aha_ally_chips_any = true;
                                        aha_pending_hp_chip_uid = Some(uid);
                                        if aha_bounce_seq.len() < 10 {
                                            let cname = player_uid_to_name
                                                .get(&uid)
                                                .cloned()
                                                .unwrap_or_else(|| format!("UID_{uid}"));
                                            aha_bounce_seq.push(("light".to_string(), cname, false));
                                        }
                                    }
                                }
                            }
                            aha_last_player_hp.insert(uid, val);
                        }
                        "CurrentSP" => {
                            let prev_sp = aha_last_player_sp.get(&uid).copied();
                            if cur_turn_is_env
                                && uid == neutral_last_player_hp_uid
                                && prev_sp.is_some_and(|p| val - p > 0.0 && val - p <= 5.0)
                            {
                                random_config_oracle.push((round2(sc.av), 70001, 0, false));
                                ally_retarget_oracle.push((round2(sc.av), 70001, uid as i32, false));
                                neutral_last_player_hp_uid = 0;
                            }
                            if val < -1.0 {
                                turn_start_ally_sp_owner = 0;
                            } else if turn_start_ally_sp_owner > 0
                                && uid != turn_start_ally_sp_owner
                                && val > 0.0
                                && prev_sp.is_none_or(|p| val > p + 4.0)
                            {
                                ally_retarget_oracle.push((
                                    round2(sc.av),
                                    turn_start_ally_sp_owner as i32,
                                    uid as i32,
                                    false,
                                ));
                                turn_start_ally_sp_owner = 0;
                            }
                            if uid == bp_draw_caster_uid && val <= 1e-6 && bp_draw_cap_carry > 0 {
                                let tot = bp_draw_cap_carry;
                                bp_draw_cap_carry = 0;
                                if is_bp_draw_delta(tot) {
                                    random_config_oracle.push((
                                        bp_draw_av,
                                        bp_draw_caster_uid as i32,
                                        if tot >= 2 { 0 } else { 1 },
                                        false,
                                    ));
                                }
                            }
                            if cur_turn_is_env && !aha_had_skill {
                                let sp_delta = prev_sp.map_or(val, |p| val - p);
                                let max_sp = player_max_sp_map.get(&uid).copied().unwrap_or(0.0);
                                if aha_pending_hp_chip_uid == Some(uid) {
                                    aha_pending_hp_chip_uid = None;
                                } else if aha_bounce_seq.len() < 10
                                    && ((1.8..=2.95).contains(&sp_delta)
                                        || (prev_sp.is_some()
                                            && max_sp > 0.0
                                            && val >= max_sp - 1e-3
                                            && (0.0..=2.95).contains(&sp_delta))
                                        || (prev_sp.is_some_and(|p| (val - p).abs() < 1e-4)
                                            && val >= 100.0
                                            && val > 0.0))
                                {
                                    let cname = player_uid_to_name
                                        .get(&uid)
                                        .cloned()
                                        .unwrap_or_else(|| format!("UID_{uid}"));
                                    aha_bounce_seq.push(("light".to_string(), cname, true));
                                }
                            }
                            if val <= 0.0 {
                                aha_last_player_sp.insert(uid, 0.0);
                            } else if prev_sp.is_some_and(|p| val <= 35.0 && val <= p + 1e-4) {
                                aha_last_player_sp.insert(uid, prev_sp.unwrap() + val);
                            } else {
                                aha_last_player_sp.insert(uid, val);
                            }
                        }
                        "CurrentSpecialSP" => {
                            let prev_ssp = last_special_sp_by_uid.insert(uid, val);
                            let delta = (val - prev_ssp.unwrap_or(0.0)).round() as i64;
                            if bp_draw_caster_uid != 0 && delta > 0 {
                                if val < 59.999 && is_bp_draw_delta(delta) {
                                    random_config_oracle.push((
                                        round2(sc.av),
                                        bp_draw_caster_uid as i32,
                                        if delta >= 2 { 0 } else { 1 },
                                        false,
                                    ));
                                } else {
                                    bp_draw_cap_carry += delta;
                                    bp_draw_av = round2(sc.av);
                                }
                            }
                        }
                        "CurExtraSpecialSP" => {
                            let extra = val.round() as i64;
                            if bp_draw_caster_uid != 0 && extra > 0 {
                                let tot = bp_draw_cap_carry + extra;
                                bp_draw_cap_carry = 0;
                                if is_bp_draw_delta(tot) {
                                    random_config_oracle.push((
                                        round2(sc.av),
                                        bp_draw_caster_uid as i32,
                                        if tot >= 2 { 0 } else { 1 },
                                        false,
                                    ));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if cur_turn_is_env && !aha_had_skill && (aha_ally_chips_any || aha_has_skill41_dmg) {
            let flp = if has_cycle_aha_extra_turn && cur_turn_av >= 149.95 {
                let rem = (cur_turn_av - 150.0) % 100.0;
                if rem.abs() <= 0.05 || (rem - 100.0).abs() <= 0.05 {
                    20.0
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let av_r = (cur_turn_av * 1e6).round() / 1e6;
            replay_aha_plan.push((av_r, flp, std::mem::take(&mut aha_bounce_seq)));
        }
        if bp_draw_caster_uid > 0 && bp_draw_cap_carry > 0 {
            let tot = bp_draw_cap_carry;
            if is_bp_draw_delta(tot) {
                random_config_oracle.push((
                    bp_draw_av,
                    bp_draw_caster_uid as i32,
                    if tot >= 2 { 0 } else { 1 },
                    false,
                ));
            }
        }
        if let Some((g_av, g_euid)) = pending_gluttony_20042_shoot.take() {
            random_config_oracle.push((g_av, g_euid as i32, 1, false));
        }
        if let Some((e_av, e_uid, e_br, _)) = active_elation_insert.take() {
            random_chance_oracle.push((e_av, e_uid as i32, false));
            random_config_oracle.push((e_av, e_uid as i32, e_br, false));
        }
        if !pending_neutral_enemy_hps.is_empty() {
            neutral_enemy_hp_hits.extend(pending_neutral_enemy_hps.drain(..));
        }
        for (h_av, v_uid) in neutral_enemy_hp_hits {
            if let Some(v_nm) = enemy_uid_map.get(&v_uid) {
                battle_event_retarget_oracle.push((h_av, v_nm.clone(), false));
            }
        }
        flush_pending(
            &mut enemy_retarget_oracle,
            &mut pending_player_atk_av,
            &mut pending_player_is_servant,
            &mut pending_player_skill_id,
            &mut pending_player_skill_type,
            &mut pending_player_primary_dmg_hits,
            &mut pending_player_primary_euids,
            &mut pending_player_sp_euids,
            &mut pending_hit_hp_euids,
            &mut pending_hit_direct_euid,
            &mut pending_hit_sp_euid,
            &mut pending_player_elation_hits,
        );
    }



    RetargetAndAhaOutput {
        enemy_retarget_oracle,
        bound_followup_retarget_oracle,
        battle_event_retarget_oracle,
        random_config_oracle,
        random_chance_oracle,
        ally_retarget_oracle,
        replay_aha_plan,
    }
}

/// Official BP-draw Elation Point (EP) delta predicate for `Avatar_Sparxie_00` (`Skill02` / UID 1501).
///
/// Derived from `Avatar_Sparxie_00_Ability.json` + `AvatarSkillConfig.json`:
/// - `Avatar_Sparxie_00_Skill02_MinorPrize` (branch 1): `Skill21` (`150109`) `ParamList[1]` = `1` EP.
/// - `Avatar_Sparxie_00_Skill02_GrandPrize` (branch 0): `Skill21` (`150109`) `ParamList[2]` (`2` EP)
///   plus `Nihilux_AhaArrival_GrandPrizeExtraEP = min(floor(_CurrentEchoPoint / 10) * 1, MaxExtra)`,
///   where `SkillAha` (`150129`) `ParamList[3]` is `8` (Lv1 -> `2..=10`) or `12` (Lv2 -> `2..=14`).
///
/// Exact legal EP delta range is therefore `1..=14` (`1` = MinorPrize, `2..=14` = GrandPrize).
#[inline]
fn is_bp_draw_delta(val: i64) -> bool {
    (1..=14).contains(&val)
}

#[cfg(test)]
mod tests {
    use super::is_bp_draw_delta;

    #[test]
    fn bp_draw_delta_matches_official_sparxie_skill21_and_skillaha_formula() {
        // MinorPrize (branch 1): 1 EP
        assert!(is_bp_draw_delta(1));
        // GrandPrize (branch 0): 2 + floor(_CurrentEchoPoint / 10) clamped to +8 (Lv1) or +12 (Lv2) => 2..=14
        for ep in 2..=14 {
            assert!(is_bp_draw_delta(ep), "expected legal GrandPrize EP delta {ep}");
        }
        // Out-of-formula values must be rejected (including 18 from non-draw SpecialSP deltas)
        for bad in [-2, -1, 0, 15, 16, 18, 20, 32] {
            assert!(!is_bp_draw_delta(bad), "expected out-of-range EP delta {bad} to be rejected");
        }
    }
}
