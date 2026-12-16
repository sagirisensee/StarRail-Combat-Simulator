//! Pre-compiled IR for official `ConfigAbility` & `Modifiers` JSON definitions.
//!
//! Decodes all `PostfixExpr` bytecodes, `DynamicKey` hashes, `Stacking` enums,
//! `_CallbackList` priority indices, and range-watcher configs ONCE at load time
//! so the battle loop performs zero JSON parsing or base64 decoding.

use crate::expr::{dotnet_hash, eval_compiled_expr, CompiledPostfixExpr};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Pre-compiled representation of an official `DynamicFloat` / `FixedValue` / `PostfixExpr`.
#[derive(Debug, Clone)]
pub enum DynamicFloatSpec {
    Fixed(f64),
    Postfix(CompiledPostfixExpr),
    DynamicKey(i32),
}

impl DynamicFloatSpec {
    /// Parse any official JSON value (`number`, `FixedValue`, `IsDynamic + PostfixExpr`, `DynamicKey`).
    pub fn from_json(v: &Value, default: f64) -> Self {
        match v {
            Value::Null => Self::Fixed(default),
            Value::Number(n) => Self::Fixed(n.as_f64().unwrap_or(default)),
            Value::Bool(b) => Self::Fixed(if *b { 1.0 } else { 0.0 }),
            Value::String(s) => Self::Fixed(s.parse::<f64>().unwrap_or(default)),
            Value::Object(map) => {
                let is_dyn = map.get("IsDynamic").and_then(Value::as_bool).unwrap_or(false);
                if is_dyn {
                    if let Some(pe_val) = map.get("PostfixExpr") {
                        if let Ok(pe) = parse_postfix_expr(pe_val) {
                            return Self::Postfix(pe);
                        }
                    }
                    if let Some(dk) = map.get("DynamicKey") {
                        if let Some(h) = parse_hash_from_value(dk) {
                            return Self::DynamicKey(h);
                        }
                    }
                }
                if let Some(fv) = map.get("FixedValue") {
                    return Self::Fixed(extract_fixed_number(fv, default));
                }
                if let Some(val) = map.get("Value") {
                    return Self::Fixed(extract_fixed_number(val, default));
                }
                if let Some(pe_val) = map.get("PostfixExpr") {
                    if let Ok(pe) = parse_postfix_expr(pe_val) {
                        return Self::Postfix(pe);
                    }
                }
                Self::Fixed(default)
            }
            _ => Self::Fixed(default),
        }
    }

    #[inline]
    pub fn eval<F>(&self, mut resolver: F, default: f64) -> f64
    where
        F: FnMut(i32) -> f64,
    {
        match self {
            Self::Fixed(v) => *v,
            Self::Postfix(pe) => eval_compiled_expr(pe, &mut resolver).unwrap_or(default),
            Self::DynamicKey(h) => resolver(*h),
        }
    }

    #[inline]
    pub fn as_fixed(&self) -> Option<f64> {
        match self {
            Self::Fixed(v) => Some(*v),
            _ => None,
        }
    }
}

fn extract_fixed_number(v: &Value, default: f64) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::Object(m) => m
            .get("Value")
            .and_then(Value::as_f64)
            .unwrap_or(default),
        Value::String(s) => s.parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

pub fn parse_hash_from_value(v: &Value) -> Option<i32> {
    match v {
        Value::Number(n) => n.as_i64().map(|x| x as i32),
        Value::String(s) => Some(dotnet_hash(s)),
        Value::Object(m) => {
            if let Some(h) = m.get("Hash").and_then(Value::as_i64) {
                return Some(h as i32);
            }
            if let Some(s) = m
                .get("Value")
                .or_else(|| m.get("RawString"))
                .and_then(Value::as_str)
            {
                if !s.is_empty() {
                    return Some(dotnet_hash(s));
                }
            }
            None
        }
        _ => None,
    }
}

pub fn parse_postfix_expr(v: &Value) -> Result<CompiledPostfixExpr, String> {
    let obj = v.as_object().ok_or_else(|| "PostfixExpr must be an object".to_string())?;
    let op_codes_b64 = obj
        .get("OpCodes")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fixed_values: Vec<f64> = obj
        .get("FixedValues")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|item| extract_fixed_number(item, 0.0)).collect())
        .unwrap_or_default();
    let dynamic_hashes: Vec<i32> = obj
        .get("DynamicHashes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|item| item.as_i64().unwrap_or(0) as i32)
                .collect()
        })
        .unwrap_or_default();
    CompiledPostfixExpr::from_base64(op_codes_b64, fixed_values, dynamic_hashes)
        .map_err(|e| e.to_string())
}

/// Official `Stacking` strategies from `simulator/vm/modifier_engine.py`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StackingType {
    Unique,
    EntityUnique,
    Replace,
    ReplaceByCaster,
    Refresh,
    Merge,
    Stack,
    Multiple,
    ReplaceButKeepLifeTime,
    RetainGlobalLatest,
    RetainGlobalLatestUnique,
    Prolong,
    Unknown(String),
}

impl StackingType {
    pub fn from_str_name(s: &str) -> Self {
        match s {
            "Unique" => Self::Unique,
            "EntityUnique" => Self::EntityUnique,
            "Replace" => Self::Replace,
            "ReplaceByCaster" => Self::ReplaceByCaster,
            "Refresh" => Self::Refresh,
            "Merge" => Self::Merge,
            "Stack" => Self::Stack,
            "Multiple" => Self::Multiple,
            "ReplaceButKeepLifeTime" => Self::ReplaceButKeepLifeTime,
            "RetainGlobalLatest" => Self::RetainGlobalLatest,
            "RetainGlobalLatestUnique" => Self::RetainGlobalLatestUnique,
            "Prolong" => Self::Prolong,
            other => Self::Unknown(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueBindType {
    Layer,
    MaxLayer,
    LifeTime,
}

#[derive(Debug, Clone, Copy)]
pub struct ValueBindSpec {
    pub hash: i32,
    pub bind_type: ValueBindType,
}

#[derive(Debug, Clone)]
pub struct CallbackDef {
    pub cb_idx: usize,
    pub event: String,
    pub priority: i32,
    pub has_attack_damage: bool,
    pub tasks: Arc<[Value]>,
}

#[derive(Debug, Clone)]
pub struct RangeWatchDef {
    pub min: DynamicFloatSpec,
    pub max: DynamicFloatSpec,
    pub min_inclusive: bool,
    pub max_inclusive: bool,
    pub trigger_clamped_change: bool,
    pub on_enter: Arc<[Value]>,
    pub on_change: Arc<[Value]>,
    pub on_exit: Arc<[Value]>,
}

impl RangeWatchDef {
    /// Evaluate official HSR range containment (`MinInclusive` defaults to `true`,
    /// `MaxInclusive` defaults to `false` for half-open `[Min, Max)` ranges unless
    /// `Min == Max` point-equality).
    pub fn contains(&self, val: f64, lo: f64, hi: f64) -> bool {
        if (hi - lo).abs() < 1e-9 {
            return (val - lo).abs() <= 1e-9;
        }
        let ge_lo = if self.min_inclusive {
            val >= lo - 1e-9
        } else {
            val > lo + 1e-9
        };
        let le_hi = if self.max_inclusive {
            val <= hi + 1e-9
        } else {
            val < hi - 1e-9
        };
        ge_lo && le_hi
    }
}

#[derive(Debug, Clone)]
pub struct PropertyChangeWatch {
    pub property: String,
    pub ranges: Vec<RangeWatchDef>,
}

#[derive(Debug, Clone)]
pub struct DynamicValueChangeWatch {
    pub key_hash: i32,
    pub scope_is_caster: bool,
    pub ranges: Vec<RangeWatchDef>,
}

#[derive(Debug, Clone)]
pub struct SubModifierSpec {
    pub name: String,
    pub reference_mod_name: String,
    pub target_type: Option<Value>,
    pub is_halo: bool,
    pub predicate: Option<Value>,
    pub dynamic_values: Vec<(i32, DynamicFloatSpec)>,
}

/// Pre-compiled `ConfigAbility` Modifier definition.
#[derive(Debug, Clone)]
pub struct ModifierDef {
    pub name: String,
    pub stacking: StackingType,
    pub has_explicit_stacking: bool,
    pub count: Option<DynamicFloatSpec>,
    pub max_layer: Option<DynamicFloatSpec>,
    pub layer_add_when_stack: Option<DynamicFloatSpec>,
    pub life_time: Option<DynamicFloatSpec>,
    pub life_step_moment: String,
    pub behavior_flags: FxHashSet<String>,
    pub status_type: String,
    pub can_dispel: Option<bool>,
    pub use_snapshot_entity: bool,
    pub dependency_on_add: Option<String>,
    pub dependency_on_remove: Option<String>,
    pub static_properties: Vec<(String, DynamicFloatSpec)>,
    pub default_dynamic_floats: Vec<(i32, f64)>,
    pub default_dynamic_strings: Vec<(String, String)>,
    pub dynamic_float_keys: FxHashSet<i32>,
    pub value_binds: Vec<ValueBindSpec>,
    pub sub_modifiers: Vec<SubModifierSpec>,
    pub callbacks_by_event: FxHashMap<String, Vec<CallbackDef>>,
    pub on_property_change: Vec<PropertyChangeWatch>,
    pub on_dynamic_value_change: Vec<DynamicValueChangeWatch>,
    pub on_elation_point_change: Vec<RangeWatchDef>,
    pub task_list_templates: FxHashMap<String, Arc<[Value]>>,
    pub ui_priority: String,
}

impl Default for ModifierDef {
    fn default() -> Self {
        Self {
            name: String::new(),
            stacking: StackingType::Unique,
            has_explicit_stacking: false,
            count: None,
            max_layer: None,
            layer_add_when_stack: None,
            life_time: None,
            life_step_moment: "TurnEnd".to_string(),
            behavior_flags: FxHashSet::default(),
            status_type: String::new(),
            can_dispel: None,
            use_snapshot_entity: false,
            dependency_on_add: None,
            dependency_on_remove: None,
            static_properties: Vec::new(),
            default_dynamic_floats: Vec::new(),
            default_dynamic_strings: Vec::new(),
            dynamic_float_keys: FxHashSet::default(),
            value_binds: Vec::new(),
            sub_modifiers: Vec::new(),
            callbacks_by_event: FxHashMap::default(),
            on_property_change: Vec::new(),
            on_dynamic_value_change: Vec::new(),
            on_elation_point_change: Vec::new(),
            task_list_templates: FxHashMap::default(),
            ui_priority: String::new(),
        }
    }
}

fn task_tree_has_attack_damage(tasks: &[Value]) -> bool {
    let mut stack: Vec<&Value> = tasks.iter().collect();
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(map) => {
                if map.get("$type").and_then(Value::as_str)
                    == Some("RPG.GameCore.DamageByAttackProperty")
                {
                    return true;
                }
                for key in [
                    "TaskList",
                    "SuccessTaskList",
                    "FailedTaskList",
                    "CallbackConfig",
                ] {
                    if let Some(Value::Array(arr)) = map.get(key) {
                        stack.extend(arr.iter());
                    }
                }
                if let Some(Value::Object(tpl)) = map.get("TemplateParamSequences") {
                    stack.extend(tpl.values());
                }
            }
            Value::Array(arr) => stack.extend(arr.iter()),
            _ => {}
        }
    }
    false
}

fn parse_range_watch(v: &Value) -> Option<RangeWatchDef> {
    let map = v.as_object()?;
    let min = map
        .get("Min")
        .map(|x| DynamicFloatSpec::from_json(x, -1e18))
        .unwrap_or(DynamicFloatSpec::Fixed(-1e18));
    let max = map
        .get("Max")
        .map(|x| DynamicFloatSpec::from_json(x, 1e18))
        .unwrap_or(DynamicFloatSpec::Fixed(1e18));
    let min_inclusive = map
        .get("MinInclusive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_inclusive = map
        .get("MaxInclusive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let trigger_clamped_change = map
        .get("TriggerClampedChange")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let extract_tasks = |k: &str| -> Arc<[Value]> {
        map.get(k)
            .and_then(Value::as_array)
            .map(|a| Arc::from(a.as_slice()))
            .unwrap_or_else(|| Arc::from([]))
    };
    Some(RangeWatchDef {
        min,
        max,
        min_inclusive,
        max_inclusive,
        trigger_clamped_change,
        on_enter: extract_tasks("OnEnterRange"),
        on_change: extract_tasks("OnChange"),
        on_exit: extract_tasks("OnExitRange"),
    })
}

impl ModifierDef {
    pub fn from_json(name: &str, v: &Value) -> Self {
        let mut def = Self {
            name: name.to_string(),
            ..Default::default()
        };
        let Some(map) = v.as_object() else {
            return def;
        };

        if let Some(s) = map.get("Stacking").and_then(Value::as_str) {
            def.stacking = StackingType::from_str_name(s);
            def.has_explicit_stacking = true;
        }
        if let Some(c) = map.get("Count") {
            def.count = Some(DynamicFloatSpec::from_json(c, 1.0));
        }
        if let Some(ml) = map.get("MaxLayer") {
            def.max_layer = Some(DynamicFloatSpec::from_json(ml, 1.0));
        }
        if let Some(la) = map.get("LayerAddWhenStack") {
            def.layer_add_when_stack = Some(DynamicFloatSpec::from_json(la, 1.0));
        }
        if let Some(lt) = map.get("LifeTime") {
            def.life_time = Some(DynamicFloatSpec::from_json(lt, 1.0));
        }
        if let Some(lsm) = map.get("LifeStepMoment").and_then(Value::as_str) {
            if !lsm.is_empty() {
                def.life_step_moment = lsm.to_string();
            }
        }
        if let Some(Value::Array(flags)) = map.get("BehaviorFlagList") {
            for f in flags {
                if let Some(s) = f.as_str() {
                    def.behavior_flags.insert(s.to_string());
                } else if let Some(n) = f.as_i64() {
                    def.behavior_flags.insert(n.to_string());
                } else if let Some(u) = f.as_u64() {
                    def.behavior_flags.insert(u.to_string());
                }
            }
        }
        if let Some(st) = map.get("StatusType").and_then(Value::as_str) {
            def.status_type = st.to_string();
        }
        def.can_dispel = map.get("CanDispel").and_then(Value::as_bool);
        def.use_snapshot_entity = map
            .get("UseSnapshotEntity")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let Some(Value::Object(props)) = map.get("Properties") {
            for (k, pv) in props {
                def.static_properties
                    .push((k.clone(), DynamicFloatSpec::from_json(pv, 0.0)));
            }
        }

        if let Some(Value::Object(dvals)) = map.get("DynamicValues") {
            if let Some(Value::Object(floats)) = dvals.get("Floats") {
                for (fk, fv) in floats {
                    let fh = fk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(fk));
                    def.dynamic_float_keys.insert(fh);
                    if let Value::Object(entry) = fv {
                        if !entry.contains_key("Value") && !entry.contains_key("FixedValue") {
                            let rtype = entry
                                .get("ReadInfo")
                                .and_then(|ri| ri.get("Type"))
                                .and_then(Value::as_str)
                                .unwrap_or("None");
                            if (rtype.is_empty() || rtype == "None") && fh == -905709724 {
                                def.default_dynamic_floats.push((fh, 0.5));
                            }
                        }
                    }
                }
            }
        }

        if let Some(Value::Object(dstrs)) = map.get("DynamicStrings") {
            for (k, sv) in dstrs {
                let s = match sv {
                    Value::Object(om) => om
                        .get("Value")
                        .or_else(|| om.get("RawString"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    Value::String(ss) => ss.clone(),
                    _ => String::new(),
                };
                def.default_dynamic_strings.push((k.clone(), s));
            }
        }

        if let Some(prio) = map
            .get("UIConfig")
            .and_then(|u| u.get("ModifierUIPriority"))
            .and_then(Value::as_str)
        {
            def.ui_priority = prio.to_string();
        }

        if let Some(Value::Object(add_cfg)) = map.get("AdditionConfig") {
            if let Some(Value::Object(dep_add)) = add_cfg.get("DependencyOnAdd") {
                if let Some(dm) = dep_add.get("DependentModifier").and_then(Value::as_str) {
                    if !dm.is_empty() {
                        def.dependency_on_add = Some(dm.to_string());
                    }
                }
            }
            if let Some(Value::Object(dep_rem)) = add_cfg.get("DependencyOnRemove") {
                if let Some(dm) = dep_rem.get("DependentModifier").and_then(Value::as_str) {
                    if !dm.is_empty() {
                        def.dependency_on_remove = Some(dm.to_string());
                    }
                }
            }
            if let Some(Value::Array(vbinds)) = add_cfg.get("ValueBindList") {
                for vb in vbinds {
                    if let Some(vbm) = vb.as_object() {
                        if let Some(h) = vbm.get("DynamicKey").and_then(parse_hash_from_value) {
                            let bt = match vbm
                                .get("BindType")
                                .and_then(Value::as_str)
                                .unwrap_or("Layer")
                            {
                                "MaxLayer" => ValueBindType::MaxLayer,
                                "LifeTime" => ValueBindType::LifeTime,
                                _ => ValueBindType::Layer,
                            };
                            def.value_binds.push(ValueBindSpec {
                                hash: h,
                                bind_type: bt,
                            });
                        }
                    }
                }
            }
            if let Some(Value::Array(subs)) = add_cfg.get("SubModifierList") {
                for sub in subs {
                    if let Some(sm) = sub.as_object() {
                        let Some(sub_name) = sm.get("Name").and_then(Value::as_str) else {
                            continue;
                        };
                        if sub_name.is_empty() {
                            continue;
                        }
                        let mut dyn_vals = Vec::new();
                        if let Some(Value::Object(dvm)) = sm.get("DynamicValues") {
                            for (dk, dv) in dvm {
                                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                                dyn_vals.push((
                                    dh,
                                    DynamicFloatSpec::from_json(dv, 0.0),
                                ));
                            }
                        }
                        def.sub_modifiers.push(SubModifierSpec {
                            name: sub_name.to_string(),
                            reference_mod_name: sm
                                .get("ReferenceModifierName")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            target_type: sm.get("TargetType").cloned(),
                            is_halo: sm
                                .get("IsHaloStatus")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            predicate: sm.get("Predicate").cloned(),
                            dynamic_values: dyn_vals,
                        });
                    }
                }
            }
        }

        if let Some(Value::Array(cbs)) = map.get("_CallbackList") {
            for (cb_idx, cb) in cbs.iter().enumerate() {
                let Some(cbm) = cb.as_object() else {
                    continue;
                };
                let Some(ev) = cbm.get("Event").and_then(Value::as_str) else {
                    continue;
                };
                if ev.is_empty() {
                    continue;
                }
                let prio = cbm.get("Priority").and_then(Value::as_i64).unwrap_or(0) as i32;
                let tasks: Arc<[Value]> = cbm
                    .get("CallbackConfig")
                    .and_then(Value::as_array)
                    .map(|a| Arc::from(a.as_slice()))
                    .unwrap_or_else(|| Arc::from([]));
                let has_atk = task_tree_has_attack_damage(&tasks);
                def.callbacks_by_event
                    .entry(ev.to_string())
                    .or_default()
                    .push(CallbackDef {
                        cb_idx,
                        event: ev.to_string(),
                        priority: prio,
                        has_attack_damage: has_atk,
                        tasks,
                    });
            }
        }

        if let Some(Value::Array(apcs)) = map.get("OnAbilityPropertyChange") {
            for apc in apcs {
                if let Some(am) = apc.as_object() {
                    let prop = am
                        .get("Property")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if prop.is_empty() {
                        continue;
                    }
                    let ranges = am
                        .get("Ranges")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(parse_range_watch).collect())
                        .unwrap_or_default();
                    def.on_property_change.push(PropertyChangeWatch {
                        property: prop,
                        ranges,
                    });
                }
            }
        }

        if let Some(Value::Array(dvcs)) = map.get("OnDynamicValueChange") {
            for dvc in dvcs {
                if let Some(dm) = dvc.as_object() {
                    let key_hash = dm
                        .get("Key")
                        .and_then(parse_hash_from_value)
                        .unwrap_or(0);
                    let scope_is_caster =
                        dm.get("ContextScope").and_then(Value::as_str) == Some("ContextCaster");
                    let ranges = dm
                        .get("Ranges")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(parse_range_watch).collect())
                        .unwrap_or_default();
                    def.on_dynamic_value_change.push(DynamicValueChangeWatch {
                        key_hash,
                        scope_is_caster,
                        ranges,
                    });
                }
            }
        }

        if let Some(Value::Array(epcs)) = map.get("OnElationPointChange") {
            def.on_elation_point_change = epcs.iter().filter_map(parse_range_watch).collect();
        }

        if let Some(Value::Array(tpls)) = map.get("TaskListTemplate") {
            for tpl in tpls {
                if let Some(tm) = tpl.as_object() {
                    let tname = tm.get("Name").and_then(Value::as_str).unwrap_or("");
                    if !tname.is_empty() {
                        let tasks: Arc<[Value]> = tm
                            .get("TaskList")
                            .and_then(Value::as_array)
                            .map(|a| Arc::from(a.as_slice()))
                            .unwrap_or_else(|| Arc::from([]));
                        def.task_list_templates.insert(tname.to_string(), tasks);
                    }
                }
            }
        }

        def
    }
}

/// Pre-compiled `ConfigAbility` definition.
#[derive(Debug, Clone, Default)]
pub struct AbilityDef {
    pub name: String,
    pub target_info_type: String,
    pub on_start: Arc<[Value]>,
    pub on_add: Arc<[Value]>,
    pub on_insert_abort: Arc<[Value]>,
    pub modifiers: FxHashMap<String, ModifierDef>,
    pub task_list_templates: FxHashMap<String, Arc<[Value]>>,
    pub default_dynamic_floats: Vec<(i32, f64)>,
}

impl AbilityDef {
    pub fn from_json(name: &str, v: &Value) -> Self {
        let mut ab = Self {
            name: name.to_string(),
            ..Default::default()
        };
        let Some(map) = v.as_object() else {
            return ab;
        };
        if let Some(ti) = map.get("TargetInfo").and_then(Value::as_object) {
            if let Some(tt) = ti.get("TargetType").and_then(Value::as_str) {
                ab.target_info_type = tt.to_string();
            }
        }
        if let Some(Value::Array(arr)) = map.get("OnStart") {
            ab.on_start = Arc::from(arr.as_slice());
        }
        if let Some(Value::Array(arr)) = map.get("OnAdd") {
            ab.on_add = Arc::from(arr.as_slice());
        }
        if let Some(Value::Array(arr)) = map.get("OnInsertAbort") {
            ab.on_insert_abort = Arc::from(arr.as_slice());
        }
        if let Some(Value::Object(mods)) = map.get("Modifiers") {
            for (mname, mval) in mods {
                ab.modifiers
                    .insert(mname.clone(), ModifierDef::from_json(mname, mval));
            }
        }
        if let Some(Value::Array(tpls)) = map.get("TaskListTemplate") {
            for tpl in tpls {
                if let Some(tm) = tpl.as_object() {
                    let tname = tm.get("Name").and_then(Value::as_str).unwrap_or("");
                    if !tname.is_empty() {
                        let tasks: Arc<[Value]> = tm
                            .get("TaskList")
                            .and_then(Value::as_array)
                            .map(|a| Arc::from(a.as_slice()))
                            .unwrap_or_else(|| Arc::from([]));
                        ab.task_list_templates.insert(tname.to_string(), tasks);
                    }
                }
            }
        }
        if let Some(Value::Object(dvals)) = map.get("DynamicValues") {
            if let Some(Value::Object(floats)) = dvals.get("Floats") {
                for (fk, fv) in floats {
                    let fh = fk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(fk));
                    if let Value::Object(entry) = fv {
                        if let Some(raw_v) = entry.get("Value") {
                            let num = match raw_v {
                                Value::Object(om) => om.get("Value").and_then(Value::as_f64).unwrap_or(0.0),
                                Value::Number(n) => n.as_f64().unwrap_or(0.0),
                                _ => 0.0,
                            };
                            ab.default_dynamic_floats.push((fh, num));
                            continue;
                        }
                        if let Some(raw_fv) = entry.get("FixedValue") {
                            let num = match raw_fv {
                                Value::Object(om) => om.get("Value").and_then(Value::as_f64).unwrap_or(0.0),
                                Value::Number(n) => n.as_f64().unwrap_or(0.0),
                                _ => 0.0,
                            };
                            ab.default_dynamic_floats.push((fh, num));
                            continue;
                        }
                        if let Some(rtype) = entry
                            .get("ReadInfo")
                            .and_then(|ri| ri.get("Type"))
                            .and_then(Value::as_str)
                        {
                            if rtype == "ClientOnly" && fh == 1681150302 {
                                ab.default_dynamic_floats.push((fh, 5.0));
                            } else if rtype == "None" && fh == -2014921304 {
                                ab.default_dynamic_floats.push((fh, 5.0));
                            }
                        }
                    }
                }
            }
        }
        ab
    }
}

/// Registry of all compiled abilities, global modifiers, and global templates for a battle simulation.
#[derive(Debug, Clone, Default)]
pub struct CompiledAbilityBundle {
    pub abilities: FxHashMap<String, AbilityDef>,
    pub global_modifiers: FxHashMap<String, ModifierDef>,
    pub global_templates: FxHashMap<String, Arc<[Value]>>,
    pub global_target_aliases: FxHashMap<String, Value>,
    pub modifier_status_types: FxHashMap<String, String>,
    pub modifier_can_dispel: FxHashMap<String, bool>,
    modifier_index: FxHashMap<String, String>,
    template_index: FxHashMap<String, String>,
    pub postfix_cache: FxHashMap<usize, CompiledPostfixExpr>,
}

fn index_postfix_exprs_in_value(v: &Value, cache: &mut FxHashMap<usize, CompiledPostfixExpr>) {
    match v {
        Value::Array(arr) => {
            for item in arr {
                index_postfix_exprs_in_value(item, cache);
            }
        }
        Value::Object(map) => {
            if let Some(pe_val) = map.get("PostfixExpr") {
                let ptr = pe_val as *const Value as usize;
                if !cache.contains_key(&ptr) {
                    if let Ok(pe) = parse_postfix_expr(pe_val) {
                        cache.insert(ptr, pe);
                    }
                }
            }
            for (k, val) in map {
                if k != "PostfixExpr" {
                    index_postfix_exprs_in_value(val, cache);
                }
            }
        }
        _ => {}
    }
}

fn index_postfix_exprs_in_slice(tasks: &[Value], cache: &mut FxHashMap<usize, CompiledPostfixExpr>) {
    for t in tasks {
        index_postfix_exprs_in_value(t, cache);
    }
}

fn index_modifier_postfix_exprs(def: &ModifierDef, cache: &mut FxHashMap<usize, CompiledPostfixExpr>) {
    for cbs in def.callbacks_by_event.values() {
        for cb in cbs {
            index_postfix_exprs_in_slice(&cb.tasks, cache);
        }
    }
    for w in &def.on_property_change {
        for r in &w.ranges {
            index_postfix_exprs_in_slice(&r.on_enter, cache);
            index_postfix_exprs_in_slice(&r.on_change, cache);
            index_postfix_exprs_in_slice(&r.on_exit, cache);
        }
    }
    for w in &def.on_dynamic_value_change {
        for r in &w.ranges {
            index_postfix_exprs_in_slice(&r.on_enter, cache);
            index_postfix_exprs_in_slice(&r.on_change, cache);
            index_postfix_exprs_in_slice(&r.on_exit, cache);
        }
    }
    for r in &def.on_elation_point_change {
        index_postfix_exprs_in_slice(&r.on_enter, cache);
        index_postfix_exprs_in_slice(&r.on_change, cache);
        index_postfix_exprs_in_slice(&r.on_exit, cache);
    }
    for t in def.task_list_templates.values() {
        index_postfix_exprs_in_slice(t, cache);
    }
}

impl CompiledAbilityBundle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_ability_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid ability JSON: {e}"))?;
        self.load_ability_value(name, &val);
        Ok(())
    }

    pub fn load_ability_value(&mut self, name: &str, val: &Value) {
        let def = AbilityDef::from_json(name, val);
        index_postfix_exprs_in_slice(&def.on_start, &mut self.postfix_cache);
        index_postfix_exprs_in_slice(&def.on_add, &mut self.postfix_cache);
        index_postfix_exprs_in_slice(&def.on_insert_abort, &mut self.postfix_cache);
        for t in def.task_list_templates.values() {
            index_postfix_exprs_in_slice(t, &mut self.postfix_cache);
        }
        for mdef in def.modifiers.values() {
            index_modifier_postfix_exprs(mdef, &mut self.postfix_cache);
        }
        for mname in def.modifiers.keys() {
            self.modifier_index
                .entry(mname.clone())
                .or_insert_with(|| name.to_string());
        }
        for tname in def.task_list_templates.keys() {
            self.template_index
                .entry(tname.clone())
                .or_insert_with(|| name.to_string());
        }
        self.abilities.insert(name.to_string(), def);
    }

    pub fn load_global_modifier_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid modifier JSON: {e}"))?;
        self.load_global_modifier_value(name, &val);
        Ok(())
    }

    pub fn load_global_modifier_value(&mut self, name: &str, val: &Value) {
        let def = ModifierDef::from_json(name, val);
        index_modifier_postfix_exprs(&def, &mut self.postfix_cache);
        self.global_modifiers.insert(name.to_string(), def);
    }

    pub fn load_global_template_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid template JSON: {e}"))?;
        self.load_global_template_value(name, &val);
        Ok(())
    }

    pub fn load_global_template_value(&mut self, name: &str, val: &Value) {
        let tasks: Arc<[Value]> = match val {
            Value::Array(arr) => Arc::from(arr.as_slice()),
            Value::Object(m) => m
                .get("TaskList")
                .and_then(Value::as_array)
                .map(|a| Arc::from(a.as_slice()))
                .unwrap_or_else(|| Arc::from([])),
            _ => Arc::from([]),
        };
        index_postfix_exprs_in_slice(&tasks, &mut self.postfix_cache);
        self.global_templates.insert(name.to_string(), tasks);
    }

    pub fn load_global_target_alias_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid target alias JSON: {e}"))?;
        self.load_global_target_alias_value(name, &val);
        Ok(())
    }

    pub fn load_global_target_alias_value(&mut self, name: &str, val: &Value) {
        self.global_target_aliases.insert(name.to_string(), val.clone());
    }

    pub fn find_template(
        &self,
        tpl_name: &str,
        ability_name: &str,
        mod_name: Option<&str>,
    ) -> Option<Arc<[Value]>> {
        if let Some(mname) = mod_name {
            if let Some(mdef) = self.lookup_modifier(mname, ability_name) {
                if let Some(t) = mdef.task_list_templates.get(tpl_name) {
                    return Some(Arc::clone(t));
                }
            }
        }
        if !ability_name.is_empty() {
            if let Some(ab) = self.abilities.get(ability_name) {
                if let Some(t) = ab.task_list_templates.get(tpl_name) {
                    return Some(Arc::clone(t));
                }
            }
        }
        if let Some(t) = self.global_templates.get(tpl_name) {
            return Some(Arc::clone(t));
        }
        if let Some(owner_ab) = self.template_index.get(tpl_name) {
            if let Some(ab) = self.abilities.get(owner_ab) {
                if let Some(t) = ab.task_list_templates.get(tpl_name) {
                    return Some(Arc::clone(t));
                }
            }
        }
        None
    }

    pub fn lookup_modifier(&self, mod_name: &str, ability_name: &str) -> Option<&ModifierDef> {
        if !ability_name.is_empty() {
            if let Some(ab) = self.abilities.get(ability_name) {
                if let Some(m) = ab.modifiers.get(mod_name) {
                    return Some(m);
                }
            }
        }
        if let Some(owner_ab) = self.modifier_index.get(mod_name) {
            if let Some(ab) = self.abilities.get(owner_ab) {
                if let Some(m) = ab.modifiers.get(mod_name) {
                    return Some(m);
                }
            }
        }
        self.global_modifiers.get(mod_name)
    }

    pub fn lookup_modifier_with_ref(
        &self,
        mod_name: &str,
        ref_name: &str,
        ability_name: &str,
    ) -> Option<&ModifierDef> {
        self.lookup_modifier(mod_name, ability_name).or_else(|| {
            if !ref_name.is_empty() && ref_name != mod_name {
                self.lookup_modifier(ref_name, ability_name)
            } else {
                None
            }
        })
    }

    pub fn get_modifier_status_type<'a>(&'a self, def: &'a ModifierDef) -> &'a str {
        self.get_modifier_status_type_for_name(&def.name, def)
    }

    pub fn get_modifier_status_type_for_name<'a>(
        &'a self,
        mod_name: &str,
        def: &'a ModifierDef,
    ) -> &'a str {
        if !mod_name.is_empty() {
            if let Some(st) = self.modifier_status_types.get(mod_name) {
                return st.as_str();
            }
        }
        if !def.status_type.is_empty() {
            return &def.status_type;
        }
        self.modifier_status_types
            .get(&def.name)
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn can_dispel_modifier(&self, def: &ModifierDef, flags: &FxHashSet<String>) -> bool {
        self.can_dispel_modifier_for_name(&def.name, Some(def), flags)
    }

    pub fn can_dispel_modifier_for_name(
        &self,
        mod_name: &str,
        def: Option<&ModifierDef>,
        flags: &FxHashSet<String>,
    ) -> bool {
        if flags.contains("UnDispellable") {
            return false;
        }
        if !mod_name.is_empty() {
            if let Some(&official) = self.modifier_can_dispel.get(mod_name) {
                return official;
            }
        }
        if let Some(d) = def {
            if let Some(&official) = self.modifier_can_dispel.get(&d.name) {
                return official;
            }
            return d.can_dispel.unwrap_or(true);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compile_ability_json_and_postfix() {
        let raw = r#"{
            "OnStart": [{"$type": "RPG.GameCore.AddModifier", "ModifierName": "M_Test"}],
            "Modifiers": {
                "M_Test": {
                    "Stacking": "Stack",
                    "MaxLayer": {"IsDynamic": false, "FixedValue": {"Value": 5}},
                    "LifeTime": {"IsDynamic": false, "FixedValue": {"Value": 2}},
                    "LifeStepMoment": "TurnEnd",
                    "BehaviorFlagList": ["UnDispellable"],
                    "Properties": {
                        "AttackAddedRatio": {"IsDynamic": false, "FixedValue": {"Value": 0.25}}
                    },
                    "_CallbackList": [
                        {"Event": "OnBeforeHitAll", "Priority": -80, "CallbackConfig": []},
                        {"Event": "OnAfterAttack", "Priority": 100, "CallbackConfig": [
                            {"$type": "RPG.GameCore.DamageByAttackProperty"}
                        ]}
                    ]
                }
            }
        }"#;
        let mut bundle = CompiledAbilityBundle::new();
        bundle.load_ability_json("Ab_Test", raw).unwrap();
        let mdef = bundle.lookup_modifier("M_Test", "Ab_Test").unwrap();
        assert_eq!(mdef.stacking, StackingType::Stack);
        assert_eq!(mdef.max_layer.as_ref().unwrap().as_fixed(), Some(5.0));
        assert_eq!(mdef.life_time.as_ref().unwrap().as_fixed(), Some(2.0));
        assert!(mdef.behavior_flags.contains("UnDispellable"));
        assert!(!bundle.can_dispel_modifier(mdef, &mdef.behavior_flags));
        let after_cbs = mdef.callbacks_by_event.get("OnAfterAttack").unwrap();
        assert_eq!(after_cbs[0].priority, 100);
        assert!(after_cbs[0].has_attack_damage);
    }

    #[test]
    fn test_modifier_status_and_dispel_lookup_prefers_instance_name() {
        let raw = r#"{
            "Modifiers": {
                "MReference_Empty": {},
                "MReference_DefaultBuff": {
                    "StatusType": "Buff",
                    "CanDispel": false
                }
            }
        }"#;
        let mut bundle = CompiledAbilityBundle::new();
        bundle.load_ability_json("Ab_Ref", raw).unwrap();
        bundle
            .modifier_status_types
            .insert("MInst_Debuff".to_string(), "Debuff".to_string());
        bundle
            .modifier_status_types
            .insert("MReference_Empty".to_string(), "Other".to_string());
        bundle
            .modifier_can_dispel
            .insert("MInst_Debuff".to_string(), true);
        bundle
            .modifier_can_dispel
            .insert("MReference_DefaultBuff".to_string(), false);

        let empty_def = bundle.lookup_modifier("MReference_Empty", "Ab_Ref").unwrap();
        let default_def = bundle
            .lookup_modifier("MReference_DefaultBuff", "Ab_Ref")
            .unwrap();
        let no_flags = FxHashSet::default();
        let mut undispellable = FxHashSet::default();
        undispellable.insert("UnDispellable".to_string());

        // Instance official table beats template def.status_type and template official table
        assert_eq!(
            bundle.get_modifier_status_type_for_name("MInst_Debuff", empty_def),
            "Debuff"
        );
        assert_eq!(
            bundle.get_modifier_status_type_for_name("MInst_Debuff", default_def),
            "Debuff"
        );
        // Unregistered instance falls back to template def.status_type, then template official table
        assert_eq!(
            bundle.get_modifier_status_type_for_name("MInst_Unknown", default_def),
            "Buff"
        );
        assert_eq!(
            bundle.get_modifier_status_type_for_name("MInst_Unknown", empty_def),
            "Other"
        );

        // can_dispel_modifier_for_name: UnDispellable flag always wins, then instance table, then template
        assert!(!bundle.can_dispel_modifier_for_name(
            "MInst_Debuff",
            Some(default_def),
            &undispellable
        ));
        assert!(bundle.can_dispel_modifier_for_name(
            "MInst_Debuff",
            Some(default_def),
            &no_flags
        ));
        assert!(!bundle.can_dispel_modifier_for_name(
            "MInst_Unknown",
            Some(default_def),
            &no_flags
        ));
    }
}
