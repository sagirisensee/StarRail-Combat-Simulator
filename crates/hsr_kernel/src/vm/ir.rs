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
                // Single pass over the BTreeMap leaf avoids up to 5 separate tree descents.
                let mut is_dyn = false;
                let mut pe_val: Option<&Value> = None;
                let mut dk_val: Option<&Value> = None;
                let mut fv_val: Option<&Value> = None;
                let mut val_val: Option<&Value> = None;
                for (k, item) in map {
                    let b = k.as_bytes();
                    match (b.len(), b.first().copied()) {
                        (9, Some(b'I')) if b == b"IsDynamic" => {
                            is_dyn = item.as_bool().unwrap_or(false)
                        }
                        (11, Some(b'P')) if b == b"PostfixExpr" => pe_val = Some(item),
                        (10, Some(b'D')) if b == b"DynamicKey" => dk_val = Some(item),
                        (10, Some(b'F')) if b == b"FixedValue" => fv_val = Some(item),
                        (5, Some(b'V')) if b == b"Value" => val_val = Some(item),
                        _ => {}
                    }
                }
                if is_dyn {
                    if let Some(pe_v) = pe_val {
                        if let Ok(pe) = parse_postfix_expr(pe_v) {
                            return Self::Postfix(pe);
                        }
                    }
                    if let Some(dk) = dk_val {
                        if let Some(h) = parse_hash_from_value(dk) {
                            return Self::DynamicKey(h);
                        }
                    }
                }
                if let Some(fv) = fv_val {
                    return Self::Fixed(extract_fixed_number(fv, default));
                }
                if let Some(val) = val_val {
                    return Self::Fixed(extract_fixed_number(val, default));
                }
                if let Some(pe_v) = pe_val {
                    if let Ok(pe) = parse_postfix_expr(pe_v) {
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

#[inline]
fn extract_fixed_number(v: &Value, default: f64) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::Object(m) => {
            for (k, item) in m {
                let b = k.as_bytes();
                if b.len() == 5 && b == b"Value" {
                    return item.as_f64().unwrap_or(default);
                }
            }
            default
        }
        Value::String(s) => s.parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

#[inline]
pub fn parse_hash_from_value(v: &Value) -> Option<i32> {
    match v {
        Value::Number(n) => n.as_i64().map(|x| x as i32),
        Value::String(s) => Some(dotnet_hash(s)),
        Value::Object(m) => {
            let mut val_s: Option<&str> = None;
            let mut raw_s: Option<&str> = None;
            for (k, item) in m {
                let b = k.as_bytes();
                match (b.len(), b.first().copied()) {
                    (4, Some(b'H')) if b == b"Hash" => {
                        if let Some(h) = item.as_i64() {
                            return Some(h as i32);
                        }
                    }
                    (5, Some(b'V')) if b == b"Value" => val_s = item.as_str(),
                    (9, Some(b'R')) if b == b"RawString" => raw_s = item.as_str(),
                    _ => {}
                }
            }
            if let Some(s) = val_s.or(raw_s) {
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
    let mut op_codes_b64 = "";
    let mut fixed_val: Option<&Value> = None;
    let mut dyn_val: Option<&Value> = None;
    for (k, item) in obj {
        let b = k.as_bytes();
        match (b.len(), b.first().copied()) {
            (7, Some(b'O')) if b == b"OpCodes" => {
                op_codes_b64 = item.as_str().unwrap_or("");
            }
            (11, Some(b'F')) if b == b"FixedValues" => fixed_val = Some(item),
            (13, Some(b'D')) if b == b"DynamicHashes" => dyn_val = Some(item),
            _ => {}
        }
    }
    let fixed_values: Vec<f64> = fixed_val
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|item| extract_fixed_number(item, 0.0)).collect())
        .unwrap_or_default();
    let dynamic_hashes: Vec<i32> = dyn_val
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
    pub compiled_tasks: Arc<[CompiledTask]>,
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
    pub compiled_on_enter: Arc<[CompiledTask]>,
    pub compiled_on_change: Arc<[CompiledTask]>,
    pub compiled_on_exit: Arc<[CompiledTask]>,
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

pub const HOT_EVENT_COUNT: usize = 32;

#[inline]
pub fn hot_event_index(name: &str) -> Option<usize> {
    let b = name.as_bytes();
    match (b.len(), b.get(2).copied(), b.last().copied()) {
        (14, Some(b'B'), Some(b'l')) if b == b"OnBeforeHitAll" => Some(0),
        (19, Some(b'B'), Some(b'l')) if b == b"OnBeforeBeingHitAll" => Some(1),
        (11, Some(b'B'), Some(b't')) if b == b"OnBeforeHit" => Some(2),
        (16, Some(b'B'), Some(b't')) if b == b"OnBeforeBeingHit" => Some(3),
        (10, Some(b'A'), Some(b't')) if b == b"OnAfterHit" => Some(4),
        (15, Some(b'A'), Some(b't')) if b == b"OnAfterBeingHit" => Some(5),
        (13, Some(b'A'), Some(b'k')) if b == b"OnAfterAttack" => Some(6),
        (20, Some(b'A'), Some(b'd')) if b == b"OnAfterBeingAttacked" => Some(7),
        (15, Some(b'P'), Some(b'k')) if b == b"OnPrepareAttack" => Some(8),
        (21, Some(b'B'), Some(b'd')) if b == b"OnBeforeBeingAttacked" => Some(9),
        (16, Some(b'B'), Some(b'e')) if b == b"OnBeforeSkillUse" => Some(10),
        (15, Some(b'A'), Some(b'e')) if b == b"OnAfterSkillUse" => Some(11),
        (22, Some(b'L'), Some(b'e')) if b == b"OnListenBeforeSkillUse" => Some(12),
        (21, Some(b'L'), Some(b'e')) if b == b"OnListenAfterSkillUse" => Some(13),
        (11, Some(b'T'), Some(b'n')) if b == b"OnTurnBegin" => Some(14),
        (9, Some(b'T'), Some(b'd')) if b == b"OnTurnEnd" => Some(15),
        (17, Some(b'L'), Some(b'n')) if b == b"OnListenTurnBegin" => Some(16),
        (15, Some(b'L'), Some(b'd')) if b == b"OnListenTurnEnd" => Some(17),
        (11, Some(b'A'), Some(b'd')) if b == b"OnActionEnd" => Some(18),
        (17, Some(b'L'), Some(b'd')) if b == b"OnListenActionEnd" => Some(19),
        (13, Some(b'A'), Some(b'n')) if b == b"OnAfterAction" => Some(20),
        (19, Some(b'L'), Some(b'n')) if b == b"OnListenAfterAction" => Some(21),
        (10, Some(b'H'), Some(b'e')) if b == b"OnHPChange" => Some(22),
        (16, Some(b'L'), Some(b'e')) if b == b"OnListenHPChange" => Some(23),
        (10, Some(b'S'), Some(b'e')) if b == b"OnSPChange" => Some(24),
        (8, Some(b'P'), Some(b'1')) if b == b"OnPhase1" => Some(25),
        (13, Some(b'M'), Some(b'd')) if b == b"OnModifierAdd" => Some(26),
        (16, Some(b'M'), Some(b'e')) if b == b"OnModifierRemove" => Some(27),
        (17, Some(b'M'), Some(b'k')) if b == b"OnModifierOnStack" => Some(28),
        (19, Some(b'L'), Some(b'd')) if b == b"OnListenModifierAdd" => Some(29),
        (22, Some(b'L'), Some(b'e')) if b == b"OnListenModifierRemove" => Some(30),
        (23, Some(b'L'), Some(b'k')) if b == b"OnListenModifierOnStack" => Some(31),
        _ => None,
    }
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
    pub hot_callbacks: [Option<Arc<[CallbackDef]>>; HOT_EVENT_COUNT],
    pub on_property_change: Arc<[PropertyChangeWatch]>,
    pub on_dynamic_value_change: Arc<[DynamicValueChangeWatch]>,
    pub on_elation_point_change: Arc<[RangeWatchDef]>,
    pub task_list_templates: FxHashMap<String, Arc<[Value]>>,
    pub compiled_templates: FxHashMap<String, Arc<[CompiledTask]>>,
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
            hot_callbacks: std::array::from_fn(|_| None),
            on_property_change: Arc::from([]),
            on_dynamic_value_change: Arc::from([]),
            on_elation_point_change: Arc::from([]),
            task_list_templates: FxHashMap::default(),
            compiled_templates: FxHashMap::default(),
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
    let on_enter = extract_tasks("OnEnterRange");
    let on_change = extract_tasks("OnChange");
    let on_exit = extract_tasks("OnExitRange");
    let compiled_on_enter = compile_task_list(&on_enter);
    let compiled_on_change = compile_task_list(&on_change);
    let compiled_on_exit = compile_task_list(&on_exit);
    Some(RangeWatchDef {
        min,
        max,
        min_inclusive,
        max_inclusive,
        trigger_clamped_change,
        on_enter,
        on_change,
        on_exit,
        compiled_on_enter,
        compiled_on_change,
        compiled_on_exit,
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
                            if rtype.is_empty() || rtype == "None" {
                                // TurnBasedGameData omits non-zero initial values for ReadInfo=None floats.
                                match fh {
                                    -905709724 => def.default_dynamic_floats.push((fh, 0.5)),
                                    -2027692504 => def.default_dynamic_floats.push((fh, -1.0)),
                                    _ => {}
                                }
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
                let compiled_tasks = compile_task_list(&tasks);
                def.callbacks_by_event
                    .entry(ev.to_string())
                    .or_default()
                    .push(CallbackDef {
                        cb_idx,
                        event: ev.to_string(),
                        priority: prio,
                        has_attack_damage: has_atk,
                        tasks,
                        compiled_tasks,
                    });
            }
        }

        if let Some(Value::Array(apcs)) = map.get("OnAbilityPropertyChange") {
            let mut list = Vec::with_capacity(apcs.len());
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
                    list.push(PropertyChangeWatch {
                        property: prop,
                        ranges,
                    });
                }
            }
            if !list.is_empty() {
                def.on_property_change = Arc::from(list);
            }
        }

        if let Some(Value::Array(dvcs)) = map.get("OnDynamicValueChange") {
            let mut list = Vec::with_capacity(dvcs.len());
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
                    list.push(DynamicValueChangeWatch {
                        key_hash,
                        scope_is_caster,
                        ranges,
                    });
                }
            }
            if !list.is_empty() {
                def.on_dynamic_value_change = Arc::from(list);
            }
        }

        if let Some(Value::Array(epcs)) = map.get("OnElationPointChange") {
            let list: Vec<RangeWatchDef> = epcs.iter().filter_map(parse_range_watch).collect();
            if !list.is_empty() {
                def.on_elation_point_change = Arc::from(list);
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
                        let compiled = compile_task_list(&tasks);
                        def.compiled_templates.insert(tname.to_string(), compiled);
                        def.task_list_templates.insert(tname.to_string(), tasks);
                    }
                }
            }
        }

        for (ev, cbs) in &def.callbacks_by_event {
            if let Some(hi) = hot_event_index(ev) {
                def.hot_callbacks[hi] = Some(Arc::from(cbs.as_slice()));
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
    pub compiled_on_start: Arc<[CompiledTask]>,
    pub compiled_on_add: Arc<[CompiledTask]>,
    pub compiled_on_insert_abort: Arc<[CompiledTask]>,
    pub modifiers: FxHashMap<String, ModifierDef>,
    pub task_list_templates: FxHashMap<String, Arc<[Value]>>,
    pub compiled_templates: FxHashMap<String, Arc<[CompiledTask]>>,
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
            ab.compiled_on_start = compile_task_list(&ab.on_start);
        }
        if let Some(Value::Array(arr)) = map.get("OnAdd") {
            ab.on_add = Arc::from(arr.as_slice());
            ab.compiled_on_add = compile_task_list(&ab.on_add);
        }
        if let Some(Value::Array(arr)) = map.get("OnInsertAbort") {
            ab.on_insert_abort = Arc::from(arr.as_slice());
            ab.compiled_on_insert_abort = compile_task_list(&ab.on_insert_abort);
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
                        let compiled = compile_task_list(&tasks);
                        ab.compiled_templates.insert(tname.to_string(), compiled);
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

/// Pre-compiled compact opcode tag for ultra-hot `ConfigAbility` tasks.
/// Keyed by `&Value as *const Value as usize` inside immutable `Arc<[Value]>` slices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TaskOpTag {
    PredicateTaskList = 1,
    SetDynamicValue = 2,
    SetDynamicValueByAddValue = 3,
    SequenceConfig = 4,
    ApplyOperation = 5,
    IncludeTaskListTemplate = 6,
    IncludeGlobalTaskListTemplate = 7,
    DamageByAttackProperty = 8,
}

impl TaskOpTag {
    #[inline]
    pub fn from_type_str(t: &str) -> Option<Self> {
        let short = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
        let b = short.as_bytes();
        match (b.len(), b.first().copied()) {
            (17, Some(b'P')) if b == b"PredicateTaskList" => Some(Self::PredicateTaskList),
            (15, Some(b'S')) if b == b"SetDynamicValue" => Some(Self::SetDynamicValue),
            (25, Some(b'S')) if b == b"SetDynamicValueByAddValue" => {
                Some(Self::SetDynamicValueByAddValue)
            }
            (14, Some(b'S')) if b == b"SequenceConfig" => Some(Self::SequenceConfig),
            (14, Some(b'A')) if b == b"ApplyOperation" => Some(Self::ApplyOperation),
            (23, Some(b'I')) if b == b"IncludeTaskListTemplate" => {
                Some(Self::IncludeTaskListTemplate)
            }
            (29, Some(b'I')) if b == b"IncludeGlobalTaskListTemplate" => {
                Some(Self::IncludeGlobalTaskListTemplate)
            }
            (22, Some(b'D')) if b == b"DamageByAttackProperty" => Some(Self::DamageByAttackProperty),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CompareOp {
    Equal,
    NotEqual,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
}

impl CompareOp {
    #[inline]
    pub fn from_str_name(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        match (b.len(), b.first().copied()) {
            (5, Some(b'E')) if b == b"Equal" => Some(Self::Equal),
            (8, Some(b'N')) if b == b"NotEqual" => Some(Self::NotEqual),
            (7, Some(b'G')) if b == b"Greater" => Some(Self::Greater),
            (12, Some(b'G')) if b == b"GreaterEqual" => Some(Self::GreaterEqual),
            (4, Some(b'L')) if b == b"Less" => Some(Self::Less),
            (9, Some(b'L')) if b == b"LessEqual" => Some(Self::LessEqual),
            _ => None,
        }
    }

    #[inline]
    pub fn eval(self, lhs: f64, rhs: f64) -> bool {
        const EPS: f64 = 1e-6;
        match self {
            Self::Equal => (lhs - rhs).abs() <= EPS,
            Self::NotEqual => (lhs - rhs).abs() > EPS,
            Self::Greater => lhs > rhs + EPS,
            Self::GreaterEqual => lhs >= rhs - EPS,
            Self::Less => lhs < rhs - EPS,
            Self::LessEqual => lhs <= rhs + EPS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TeamMatchKind {
    Light,
    Dark,
    Neutral,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CompiledTargetAlias {
    Caster,
    ModifierOwnerEntity,
    ParamEntity,
    ParamEntity2,
    AbilityTargetEntity,
    InherentTargetEntity,
    CurrentTurnOwnerEntity,
    CurrentTurnActionEntity,
    DamageDefenderEntity,
    DamageAttackerEntity,
}

impl CompiledTargetAlias {
    #[inline]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Caster => "Caster",
            Self::ModifierOwnerEntity => "ModifierOwnerEntity",
            Self::ParamEntity => "ParamEntity",
            Self::ParamEntity2 => "ParamEntity2",
            Self::AbilityTargetEntity => "AbilityTargetEntity",
            Self::InherentTargetEntity => "InherentTargetEntity",
            Self::CurrentTurnOwnerEntity => "CurrentTurnOwnerEntity",
            Self::CurrentTurnActionEntity => "CurrentTurnActionEntity",
            Self::DamageDefenderEntity => "DamageDefenderEntity",
            Self::DamageAttackerEntity => "DamageAttackerEntity",
        }
    }

    #[inline]
    fn from_alias_str(s: &str) -> Option<Self> {
        let a = s.trim();
        let b = a.as_bytes();
        match (b.len(), b.first().copied()) {
            (6, Some(b'C')) if b == b"Caster" => Some(Self::Caster),
            (19, Some(b'M')) if b == b"ModifierOwnerEntity" => Some(Self::ModifierOwnerEntity),
            (11, Some(b'P')) if b == b"ParamEntity" => Some(Self::ParamEntity),
            (12, Some(b'P')) if b == b"ParamEntity2" => Some(Self::ParamEntity2),
            (19, Some(b'A')) if b == b"AbilityTargetEntity" => Some(Self::AbilityTargetEntity),
            (20, Some(b'I')) if b == b"InherentTargetEntity" => Some(Self::InherentTargetEntity),
            (22, Some(b'C')) if b == b"CurrentTurnOwnerEntity" => {
                Some(Self::CurrentTurnOwnerEntity)
            }
            (23, Some(b'C')) if b == b"CurrentTurnActionEntity" => {
                Some(Self::CurrentTurnActionEntity)
            }
            (20, Some(b'D')) if b == b"DamageDefenderEntity" => Some(Self::DamageDefenderEntity),
            (20, Some(b'D')) if b == b"DamageAttackerEntity" => Some(Self::DamageAttackerEntity),
            _ => None,
        }
    }

    fn from_spec(spec: Option<&Value>) -> Option<Self> {
        match spec {
            None | Some(Value::Null) => Some(Self::Caster),
            Some(Value::String(s)) => Self::from_alias_str(s),
            Some(Value::Object(map)) => {
                let mut t = "";
                let mut alias: Option<&str> = None;
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (5, Some(b'$')) if kb == b"$type" => t = v.as_str().unwrap_or(""),
                        (5, Some(b'A')) if kb == b"Alias" => alias = v.as_str(),
                        _ => {}
                    }
                }
                let is_alias = t == "RPG.GameCore.TargetAlias" || (t.is_empty() && alias.is_some());
                if is_alias {
                    Self::from_alias_str(alias.unwrap_or(""))
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Pre-compiled representation of hot leaf `ConfigAbility` predicates.
#[derive(Debug, Clone)]
pub enum CompiledPred {
    TargetAliveState {
        target: CompiledTargetAlias,
        want_dead: bool,
        allow_limbo: bool,
        inverse: bool,
    },
    TargetTeam {
        target: CompiledTargetAlias,
        team: TeamMatchKind,
        inverse: bool,
    },
    TargetEntityType {
        target: CompiledTargetAlias,
        bits: u8,
        inverse: bool,
    },
    ContainBehaviorFlag {
        target: CompiledTargetAlias,
        flag: String,
        inverse: bool,
    },
    IsContainModifier {
        target: CompiledTargetAlias,
        mod_name: String,
        only_caster_added: bool,
        inverse: bool,
    },
    IsDamageType {
        mask: u8,
        inverse: bool,
    },
    CompareDynamicValue {
        target: CompiledTargetAlias,
        has_target_type: bool,
        key_hash: i32,
        ctx_is_template: bool,
        rhs: f64,
        cmp: CompareOp,
        inverse: bool,
    },
    AttackType {
        types: Box<[Box<str>]>,
        inverse: bool,
    },
    CurrentSkillType {
        want_norm: Box<str>,
        check_regard: bool,
        inverse: bool,
    },
    RankActivated {
        target: CompiledTargetAlias,
        trigger_hash: i32,
        inverse: bool,
    },
    CompareBP {
        rhs: f64,
        cmp: CompareOp,
        inverse: bool,
    },
    CheckModifierCallBackName {
        mod_name: Box<str>,
        inverse: bool,
    },
    IsDamageCritical {
        inverse: bool,
    },
    IsConvertDamage {
        inverse: bool,
    },
    IsSplitDamage {
        inverse: bool,
    },
    IsInElationTime {
        inverse: bool,
    },
    IsInsertAction {
        inverse: bool,
    },
    CompareChangeValue {
        rhs: f64,
        cmp: CompareOp,
        index: u8,
        inverse: bool,
    },
    CompareAbilityProperty {
        target: CompiledTargetAlias,
        prop: Box<str>,
        rhs: f64,
        cmp: CompareOp,
        inverse: bool,
    },
    CheckModifierCallBackBehaviorFlag {
        flag: Box<str>,
        inverse: bool,
    },
    CheckModifierCallBackIsSelf {
        inverse: bool,
    },
    IsCurrentModifierAlive {
        inverse: bool,
    },
    TargetListIntersects {
        t1: CompiledTargetAlias,
        t2: CompiledTargetAlias,
        inverse: bool,
    },
}

fn compile_elem_bit(raw: &str) -> u8 {
    match raw.trim() {
        "Physical" => 1 << 0,
        "Fire" => 1 << 1,
        "Ice" => 1 << 2,
        "Lightning" | "Thunder" => 1 << 3,
        "Wind" => 1 << 4,
        "Quantum" => 1 << 5,
        "Imaginary" => 1 << 6,
        _ => 0,
    }
}

fn compile_entity_type_bits(want: &str) -> u8 {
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

fn compile_alive_mask(mask: &str, alive_state: Option<&str>) -> (bool, bool) {
    let alive_is_dead = alive_state.is_some_and(|s| s == "Dead");
    match mask {
        "" | "Alive" => (alive_is_dead, false),
        "Dead" => (true, false),
        _ => (
            mask.contains("Dead") || alive_is_dead,
            mask.contains("Limbo")
                || mask.contains("Revivable")
                || mask.contains("Deathrattle")
                || mask.contains("Dying"),
        ),
    }
}

fn compile_fixed_float_opt(v: Option<&Value>, default: f64) -> Option<f64> {
    match v {
        None | Some(Value::Null) => Some(default),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s.parse::<f64>().ok(),
        Some(Value::Object(map)) => {
            if map.get("IsDynamic").and_then(Value::as_bool).unwrap_or(false) {
                return None;
            }
            if let Some(fv) = map.get("FixedValue") {
                return Some(extract_fixed_number(fv, default));
            }
            if let Some(val) = map.get("Value") {
                return Some(extract_fixed_number(val, default));
            }
            if map.contains_key("PostfixExpr") || map.contains_key("DynamicKey") {
                return None;
            }
            Some(default)
        }
        _ => None,
    }
}

fn compile_simple_mod_name(
    mod_name_val: Option<&Value>,
    ref_mod_val: Option<&Value>,
) -> Option<String> {
    match mod_name_val {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(m)) => {
            if m.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                return None;
            }
            let s = m
                .get("Value")
                .or_else(|| m.get("RawString"))
                .and_then(Value::as_str)?;
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        }
        None | Some(Value::Null) => match ref_mod_val {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Object(m)) => {
                let s = m
                    .get("Value")
                    .or_else(|| m.get("RawString"))
                    .and_then(Value::as_str)?;
                if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn try_compile_predicate(map: &serde_json::Map<String, Value>) -> Option<CompiledPred> {
    let t = map.get("$type").and_then(Value::as_str)?;
    let short = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
    let sb = short.as_bytes();
    let inverse = map.get("Inverse").and_then(Value::as_bool).unwrap_or(false);
    match (sb.len(), sb.first().copied()) {
        (18, Some(b'B')) if sb == b"ByTargetAliveState" => {
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let mask = map.get("AliveStateMask").and_then(Value::as_str).unwrap_or("");
            let alive_state = map.get("AliveState").and_then(Value::as_str);
            let (want_dead, allow_limbo) = compile_alive_mask(mask, alive_state);
            Some(CompiledPred::TargetAliveState {
                target,
                want_dead,
                allow_limbo,
                inverse,
            })
        }
        (12, Some(b'B')) if sb == b"ByTargetTeam" => {
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let want = map.get("Team").and_then(Value::as_str).unwrap_or("");
            let team = match want {
                "TeamLight" | "Light" => TeamMatchKind::Light,
                "TeamDark" | "Dark" => TeamMatchKind::Dark,
                "TeamNeutral" | "Neutral" => TeamMatchKind::Neutral,
                _ => TeamMatchKind::None,
            };
            Some(CompiledPred::TargetTeam {
                target,
                team,
                inverse,
            })
        }
        (18, Some(b'B')) if sb == b"ByTargetEntityType" => {
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let et = map
                .get("EntityType")
                .or_else(|| map.get("EntityTypeMask"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(CompiledPred::TargetEntityType {
                target,
                bits: compile_entity_type_bits(et),
                inverse,
            })
        }
        (21, Some(b'B')) if sb == b"ByContainBehaviorFlag" => {
            if map.get("CasterFilter").is_some() {
                return None;
            }
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let flag = map
                .get("BehaviorFlag")
                .or_else(|| map.get("Flag"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(CompiledPred::ContainBehaviorFlag {
                target,
                flag: flag.to_string(),
                inverse,
            })
        }
        (19, Some(b'B')) if sb == b"ByIsContainModifier" => {
            if map.get("CasterFilter").is_some() {
                return None;
            }
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let mod_name = compile_simple_mod_name(
                map.get("ModifierName"),
                map.get("ReferenceModifierName"),
            )?;
            let only_caster_added = map
                .get("OnlyCheckCasterAdded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(CompiledPred::IsContainModifier {
                target,
                mod_name,
                only_caster_added,
                inverse,
            })
        }
        (14, Some(b'B')) if sb == b"ByIsDamageType" => {
            if map.get("TargetType").is_some() {
                return None;
            }
            let mut mask = 0u8;
            if let Some(arr) = map.get("DamageTypeList").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        mask |= compile_elem_bit(s);
                    }
                }
            }
            if mask == 0 {
                if let Some(dt) = map.get("DamageType") {
                    let s = dt
                        .as_str()
                        .or_else(|| {
                            dt.as_object()
                                .and_then(|om| om.get("DamageType"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("");
                    mask = compile_elem_bit(s);
                }
            }
            Some(CompiledPred::IsDamageType { mask, inverse })
        }
        (21, Some(b'B')) if sb == b"ByCompareDynamicValue" => {
            if map.get("DynamicValue").is_some() {
                return None;
            }
            let rhs = compile_fixed_float_opt(map.get("CompareValue"), 0.0)?;
            let cmp = CompareOp::from_str_name(
                map.get("CompareType").and_then(Value::as_str).unwrap_or("Equal"),
            )?;
            let key_hash = map
                .get("DynamicKey")
                .and_then(parse_hash_from_value)
                .unwrap_or_else(|| dotnet_hash(""));
            let has_target_type = map.get("TargetType").is_some();
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let ctx_is_template = map
                .get("ContextScope")
                .and_then(Value::as_str)
                .is_some_and(|s| s == "ContextTaskTemplate");
            Some(CompiledPred::CompareDynamicValue {
                target,
                has_target_type,
                key_hash,
                ctx_is_template,
                rhs,
                cmp,
                inverse,
            })
        }
        (12, Some(b'B')) if sb == b"ByAttackType" => {
            let mut types: Vec<Box<str>> = Vec::new();
            if let Some(arr) = map.get("AttackTypes").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        types.push(s.into());
                    }
                }
            } else if let Some(s) = map.get("AttackType").and_then(Value::as_str) {
                if !s.is_empty() {
                    types.push(s.into());
                }
            }
            Some(CompiledPred::AttackType {
                types: types.into_boxed_slice(),
                inverse,
            })
        }
        (18, Some(b'B')) if sb == b"ByCurrentSkillType" => {
            let want = map
                .get("SkillType")
                .and_then(Value::as_str)
                .unwrap_or("Normal");
            let check_regard = map
                .get("CheckRegardAsSkillType")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let want_norm = match want {
                "BPSkill" | "Skill" => "Skill",
                other => other,
            };
            Some(CompiledPred::CurrentSkillType {
                want_norm: want_norm.into(),
                check_regard,
                inverse,
            })
        }
        (15, Some(b'B')) if sb == b"ByRankActivated" => {
            let t_spec = map.get("TargetType").filter(|v| !v.is_null());
            let target = CompiledTargetAlias::from_spec(t_spec)?;
            let trigger_hash = map
                .get("TriggerKey")
                .and_then(|v| v.as_object())
                .and_then(|om| om.get("Hash"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            Some(CompiledPred::RankActivated {
                target,
                trigger_hash,
                inverse,
            })
        }
        (11, Some(b'B')) if sb == b"ByCompareBP" => {
            let rhs = compile_fixed_float_opt(map.get("CompareValue"), 0.0)?;
            let cmp = CompareOp::from_str_name(
                map.get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal"),
            )?;
            Some(CompiledPred::CompareBP { rhs, cmp, inverse })
        }
        (27, Some(b'B')) if sb == b"ByCheckModifierCallBackName" => {
            let mod_name = compile_simple_mod_name(map.get("ModifierName"), None)?;
            Some(CompiledPred::CheckModifierCallBackName {
                mod_name: mod_name.into_boxed_str(),
                inverse,
            })
        }
        (18, Some(b'B')) if sb == b"ByIsDamageCritical" => {
            Some(CompiledPred::IsDamageCritical { inverse })
        }
        (17, Some(b'B')) if sb == b"ByIsConvertDamage" => {
            Some(CompiledPred::IsConvertDamage { inverse })
        }
        (15, Some(b'B')) if sb == b"ByIsSplitDamage" => {
            Some(CompiledPred::IsSplitDamage { inverse })
        }
        (17, Some(b'B')) if sb == b"ByIsInElationTime" => {
            Some(CompiledPred::IsInElationTime { inverse })
        }
        (16, Some(b'B')) if sb == b"ByIsInsertAction" => {
            Some(CompiledPred::IsInsertAction { inverse })
        }
        (20, Some(b'B')) if sb == b"ByCompareChangeValue" => {
            let rhs = compile_fixed_float_opt(map.get("CompareValue"), 0.0)?;
            let cmp = CompareOp::from_str_name(
                map.get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal"),
            )?;
            let index = map
                .get("ChangeValueIndex")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u8;
            Some(CompiledPred::CompareChangeValue {
                rhs,
                cmp,
                index,
                inverse,
            })
        }
        (24, Some(b'B')) if sb == b"ByCompareAbilityProperty" => {
            let target = CompiledTargetAlias::from_spec(map.get("TargetType"))?;
            let prop = map.get("Property").and_then(Value::as_str).unwrap_or("");
            let rhs = compile_fixed_float_opt(map.get("CompareValue"), 0.0)?;
            let cmp = CompareOp::from_str_name(
                map.get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal"),
            )?;
            Some(CompiledPred::CompareAbilityProperty {
                target,
                prop: prop.into(),
                rhs,
                cmp,
                inverse,
            })
        }
        (35, Some(b'B')) if sb == b"ByCheckModifierCallBackBehaviorFlag" => {
            let want = map
                .get("BehaviorFlag")
                .and_then(Value::as_str)
                .or_else(|| map.get("Flag").and_then(Value::as_str))
                .unwrap_or("");
            Some(CompiledPred::CheckModifierCallBackBehaviorFlag {
                flag: want.into(),
                inverse,
            })
        }
        (29, Some(b'B')) if sb == b"ByCheckModifierCallBackIsSelf" => {
            Some(CompiledPred::CheckModifierCallBackIsSelf { inverse })
        }
        (24, Some(b'B')) if sb == b"ByIsCurrentModifierAlive" => {
            Some(CompiledPred::IsCurrentModifierAlive { inverse })
        }
        (22, Some(b'B')) if sb == b"ByTargetListIntersects" => {
            let t1 = CompiledTargetAlias::from_spec(map.get("FirstTargetType"))?;
            let t2 = CompiledTargetAlias::from_spec(map.get("SecondTargetType"))?;
            Some(CompiledPred::TargetListIntersects { t1, t2, inverse })
        }
        _ => None,
    }
}

/// Direct pre-compiled predicate AST node (zero pointer-hash table lookup on hot paths).
#[derive(Debug, Clone)]
pub enum CompiledPredNode {
    AlwaysTrue,
    And {
        items: Box<[CompiledPredNode]>,
        inverse: bool,
    },
    Any {
        items: Box<[CompiledPredNode]>,
        inverse: bool,
    },
    Not {
        inner: Box<CompiledPredNode>,
        inverse: bool,
    },
    Leaf {
        pred: CompiledPred,
        raw: Box<Value>,
    },
    Raw(Value),
}

impl CompiledPredNode {
    pub fn from_json(v: Option<&Value>) -> Self {
        let Some(val) = v else {
            return Self::AlwaysTrue;
        };
        let Some(map) = val.as_object() else {
            return Self::AlwaysTrue;
        };
        if map.is_empty() {
            return Self::AlwaysTrue;
        }
        let t = map.get("$type").and_then(Value::as_str).unwrap_or("");
        let short = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
        let inverse = map.get("Inverse").and_then(Value::as_bool).unwrap_or(false);
        match short {
            "ByAnd" => {
                let items: Vec<CompiledPredNode> = map
                    .get("PredicateList")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|p| CompiledPredNode::from_json(Some(p)))
                            .collect()
                    })
                    .unwrap_or_default();
                Self::And {
                    items: items.into_boxed_slice(),
                    inverse,
                }
            }
            "ByAny" => {
                let items: Vec<CompiledPredNode> = map
                    .get("PredicateList")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|p| CompiledPredNode::from_json(Some(p)))
                            .collect()
                    })
                    .unwrap_or_default();
                Self::Any {
                    items: items.into_boxed_slice(),
                    inverse,
                }
            }
            "ByNot" => Self::Not {
                inner: Box::new(CompiledPredNode::from_json(map.get("Predicate"))),
                inverse,
            },
            _ => {
                if let Some(cp) = try_compile_predicate(map) {
                    Self::Leaf {
                        pred: cp,
                        raw: Box::new(val.clone()),
                    }
                } else {
                    Self::Raw(val.clone())
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledIncludeTemplate {
    pub name: Box<str>,
    pub is_super_break: bool,
    pub dyn_values: Box<[(i32, DynamicFloatSpec)]>,
}

#[derive(Debug, Clone)]
pub struct CompiledSetDynamicValue {
    pub key_hash: i32,
    pub value: DynamicFloatSpec,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct CompiledSetDynamicValueByAddValue {
    pub key_hash: i32,
    pub delta: DynamicFloatSpec,
    pub min: Option<DynamicFloatSpec>,
    pub max: Option<DynamicFloatSpec>,
    pub scope: Box<str>,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct CompiledModifyDamageDataEntry {
    pub key: Box<str>,
    pub value: DynamicFloatSpec,
    pub is_set: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledStackProperty {
    pub prop_name: Box<str>,
    pub value: DynamicFloatSpec,
    pub is_refresh: bool,
    pub is_convert: bool,
    pub alive_only_check: bool,
    pub is_max_hp_prop: bool,
    pub is_dirty_hp_ratio: bool,
    pub is_speed_override: bool,
    pub is_base_speed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModDynFunc {
    Set,
    Add,
    Sub,
    Mul,
    MaxSet,
    MinSet,
}

#[derive(Debug, Clone)]
pub struct CompiledSetModifierDynamicValue {
    pub key_hash: i32,
    pub value: DynamicFloatSpec,
    pub func: ModDynFunc,
}

/// Direct pre-compiled task IR node for the hottest `ConfigAbility` control-flow and leaf tasks.
#[derive(Debug, Clone)]
pub enum CompiledTask {
    Sequence(Arc<[CompiledTask]>),
    PredicateTaskList {
        pred: Box<CompiledPredNode>,
        success: Arc<[CompiledTask]>,
        failed: Arc<[CompiledTask]>,
    },
    DamageByAttackProperty(Value),
    IncludeTemplate(Box<CompiledIncludeTemplate>),
    SetDynamicValue(Box<CompiledSetDynamicValue>),
    SetDynamicValueByAddValue(Box<CompiledSetDynamicValueByAddValue>),
    ModifyDamageData(Box<[CompiledModifyDamageDataEntry]>),
    StackProperty(Box<CompiledStackProperty>),
    SetModifierDynamicValue(Box<CompiledSetModifierDynamicValue>),
    Raw(Value),
}

fn slice_has_direct_random_config(val: Option<&Value>) -> bool {
    val.and_then(Value::as_array).is_some_and(|arr| {
        arr.iter().any(|item| {
            item.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.RandomConfig")
        })
    })
}

fn pred_contains_random_chance(v: Option<&Value>) -> bool {
    let Some(val) = v else {
        return false;
    };
    let Some(map) = val.as_object() else {
        return false;
    };
    if map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ByRandomChance") {
        return true;
    }
    if let Some(arr) = map.get("PredicateList").and_then(Value::as_array) {
        if arr.iter().any(|p| pred_contains_random_chance(Some(p))) {
            return true;
        }
    }
    if let Some(inner) = map.get("Predicate") {
        if pred_contains_random_chance(Some(inner)) {
            return true;
        }
    }
    false
}

fn is_action_delay_pair(succ: Option<&Value>, fail: Option<&Value>) -> bool {
    match (succ.and_then(Value::as_array), fail.and_then(Value::as_array)) {
        (Some(s), Some(f)) if s.len() == 1 && f.len() == 1 => {
            s[0].get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                && f[0].get("$type").and_then(Value::as_str)
                    == Some("RPG.GameCore.ModifyActionDelay")
        }
        _ => false,
    }
}

pub fn compile_task_list(tasks: &[Value]) -> Arc<[CompiledTask]> {
    if tasks.is_empty() {
        return Arc::from([]);
    }
    let compiled: Vec<CompiledTask> = tasks
        .iter()
        .map(|task| {
            let Some(map) = task.as_object() else {
                return CompiledTask::Raw(task.clone());
            };
            let t = if let Some((k, v)) = map.iter().next() {
                if k == "$type" {
                    v.as_str().unwrap_or("")
                } else {
                    map.get("$type").and_then(Value::as_str).unwrap_or("")
                }
            } else {
                ""
            };
            let short = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
            match short {
                "SequenceConfig" | "ApplyOperation" => {
                    let inner = map
                        .get("TaskList")
                        .and_then(Value::as_array)
                        .map(|a| compile_task_list(a.as_slice()))
                        .unwrap_or_else(|| Arc::from([]));
                    CompiledTask::Sequence(inner)
                }
                "PredicateTaskList" => {
                    let pred_v = map.get("Predicate");
                    let succ_v = map.get("SuccessTaskList");
                    let fail_v = map.get("FailedTaskList");
                    if pred_contains_random_chance(pred_v)
                        || slice_has_direct_random_config(succ_v)
                        || slice_has_direct_random_config(fail_v)
                        || is_action_delay_pair(succ_v, fail_v)
                    {
                        CompiledTask::Raw(task.clone())
                    } else {
                        let pred = Box::new(CompiledPredNode::from_json(pred_v));
                        let success = succ_v
                            .and_then(Value::as_array)
                            .map(|a| compile_task_list(a.as_slice()))
                            .unwrap_or_else(|| Arc::from([]));
                        let failed = fail_v
                            .and_then(Value::as_array)
                            .map(|a| compile_task_list(a.as_slice()))
                            .unwrap_or_else(|| Arc::from([]));
                        CompiledTask::PredicateTaskList {
                            pred,
                            success,
                            failed,
                        }
                    }
                }
                "DamageByAttackProperty" => CompiledTask::DamageByAttackProperty(task.clone()),
                "IncludeTaskListTemplate" | "IncludeGlobalTaskListTemplate" => {
                    let static_name = map
                        .get("Name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let has_strs = map
                        .get("DynamicStrings")
                        .and_then(Value::as_object)
                        .is_some_and(|m| !m.is_empty());
                    let has_seqs = map
                        .get("TemplateParamSequences")
                        .and_then(Value::as_object)
                        .is_some_and(|m| !m.is_empty());
                    let has_pt = map.get("ParamTarget").is_some();
                    if let (Some(name), false, false, false) =
                        (static_name, has_strs, has_seqs, has_pt)
                    {
                        let dyn_values: Vec<(i32, DynamicFloatSpec)> = map
                            .get("DynamicValues")
                            .and_then(Value::as_object)
                            .map(|dmap| {
                                dmap.iter()
                                    .map(|(dk, dv)| {
                                        (dotnet_hash(dk), DynamicFloatSpec::from_json(dv, 0.0))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        CompiledTask::IncludeTemplate(Box::new(CompiledIncludeTemplate {
                            name: name.into(),
                            is_super_break: name.contains("SuperBreak"),
                            dyn_values: dyn_values.into_boxed_slice(),
                        }))
                    } else {
                        CompiledTask::Raw(task.clone())
                    }
                }
                "SetDynamicValue" => {
                    let key_hash = map
                        .get("DynamicKey")
                        .or_else(|| map.get("Key"))
                        .and_then(parse_hash_from_value)
                        .unwrap_or(0);
                    let value = map
                        .get("Value")
                        .or_else(|| map.get("ResetValue"))
                        .map(|v| DynamicFloatSpec::from_json(v, 0.0))
                        .unwrap_or(DynamicFloatSpec::Fixed(0.0));
                    CompiledTask::SetDynamicValue(Box::new(CompiledSetDynamicValue {
                        key_hash,
                        value,
                        raw: task.clone(),
                    }))
                }
                "SetDynamicValueByAddValue" => {
                    let key_hash = map
                        .get("DynamicKey")
                        .or_else(|| map.get("Key"))
                        .and_then(parse_hash_from_value)
                        .unwrap_or(0);
                    let delta = map
                        .get("AddValue")
                        .or_else(|| map.get("Value"))
                        .map(|v| DynamicFloatSpec::from_json(v, 0.0))
                        .unwrap_or(DynamicFloatSpec::Fixed(0.0));
                    let min = map
                        .get("Min")
                        .map(|v| DynamicFloatSpec::from_json(v, -1e18));
                    let max = map
                        .get("Max")
                        .map(|v| DynamicFloatSpec::from_json(v, 1e18));
                    let scope = map
                        .get("ContextScope")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into();
                    CompiledTask::SetDynamicValueByAddValue(Box::new(
                        CompiledSetDynamicValueByAddValue {
                            key_hash,
                            delta,
                            min,
                            max,
                            scope,
                            raw: task.clone(),
                        },
                    ))
                }
                "ModifyDamageData" => {
                    if map.contains_key("Property") || map.contains_key("DamageProperty") {
                        CompiledTask::Raw(task.clone())
                    } else {
                        let mut entries = Vec::new();
                        for (k, v) in map {
                            if matches!(k.as_str(), "$type" | "TargetType") {
                                continue;
                            }
                            if !matches!(v, Value::Number(_) | Value::Bool(_) | Value::Object(_)) {
                                continue;
                            }
                            let is_set = matches!(
                                k.as_str(),
                                "AttackData_ConstFinalDamage"
                                    | "AttackData_ElationPointNum"
                                    | "AttackData_EnableElationPointMultiplier"
                                    | "Attacker_FixedCriticalChance"
                                    | "AttackData_ForceCritical"
                            );
                            entries.push(CompiledModifyDamageDataEntry {
                                key: k.as_str().into(),
                                value: DynamicFloatSpec::from_json(v, 0.0),
                                is_set,
                            });
                        }
                        CompiledTask::ModifyDamageData(entries.into_boxed_slice())
                    }
                }
                "StackProperty" | "ModifyProperty" => {
                    let prop_name = map.get("Property").and_then(Value::as_str).unwrap_or("");
                    if short == "ModifyProperty" && prop_name == "CurExtraSpecialSP" {
                        CompiledTask::Raw(task.clone())
                    } else {
                        let value = map
                            .get("ModifyValue")
                            .or_else(|| map.get("PropertyValue"))
                            .or_else(|| map.get("Value"))
                            .map(|v| DynamicFloatSpec::from_json(v, 0.0))
                            .unwrap_or(DynamicFloatSpec::Fixed(0.0));
                        let is_refresh = map
                            .get("IsRefresh")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || short == "ModifyProperty";
                        CompiledTask::StackProperty(Box::new(CompiledStackProperty {
                            prop_name: prop_name.into(),
                            value,
                            is_refresh,
                            is_convert: prop_name.ends_with("Convert"),
                            alive_only_check: short == "StackProperty"
                                && map
                                    .get("AliveOnly")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true),
                            is_max_hp_prop: crate::vm::modifier_engine::is_max_hp_affecting_prop(
                                prop_name,
                            ),
                            is_dirty_hp_ratio: prop_name == "DirtyHPRatio",
                            is_speed_override: prop_name == "SpeedOverride",
                            is_base_speed: prop_name == "BaseSpeed",
                        }))
                    }
                }
                "SetModifierDynamicValue" => {
                    if map.contains_key("ModifierName") || map.contains_key("TargetType") {
                        CompiledTask::Raw(task.clone())
                    } else {
                        let key_hash = map
                            .get("DynamicKey")
                            .or_else(|| map.get("Key"))
                            .and_then(parse_hash_from_value)
                            .unwrap_or(0);
                        let value = map
                            .get("NewValue")
                            .or_else(|| map.get("Value"))
                            .map(|v| DynamicFloatSpec::from_json(v, 0.0))
                            .unwrap_or(DynamicFloatSpec::Fixed(0.0));
                        let func = match map
                            .get("ModifyFunction")
                            .and_then(Value::as_str)
                            .unwrap_or("Set")
                        {
                            "Add" => ModDynFunc::Add,
                            "Sub" | "Minus" => ModDynFunc::Sub,
                            "Multiply" | "Mul" => ModDynFunc::Mul,
                            "MaxSet" => ModDynFunc::MaxSet,
                            "MinSet" => ModDynFunc::MinSet,
                            _ => ModDynFunc::Set,
                        };
                        CompiledTask::SetModifierDynamicValue(Box::new(
                            CompiledSetModifierDynamicValue {
                                key_hash,
                                value,
                                func,
                            },
                        ))
                    }
                }
                _ => CompiledTask::Raw(task.clone()),
            }
        })
        .collect();
    Arc::from(compiled)
}

/// Registry of all compiled abilities, global modifiers, and global templates for a battle simulation.
#[derive(Debug, Default)]
pub struct CompiledAbilityBundle {
    pub abilities: FxHashMap<String, AbilityDef>,
    pub global_modifiers: FxHashMap<String, ModifierDef>,
    pub global_templates: FxHashMap<String, Arc<[Value]>>,
    pub compiled_global_templates: FxHashMap<String, Arc<[CompiledTask]>>,
    pub global_target_aliases: FxHashMap<String, Value>,
    pub global_alias_shadows_atomic: bool,
    pub modifier_status_types: FxHashMap<String, String>,
    pub modifier_can_dispel: FxHashMap<String, bool>,
    modifier_index: FxHashMap<String, String>,
    modifier_flat: FxHashMap<String, Option<(u32, Arc<ModifierDef>)>>,
    modifier_defs_by_id: Vec<Arc<ModifierDef>>,
    modifier_id_by_ab_mod: FxHashMap<(String, String), u32>,
    global_modifier_ids: FxHashMap<String, u32>,
    flat_ability_count: usize,
    flat_global_count: usize,
    template_index: FxHashMap<String, String>,
    pub postfix_cache: FxHashMap<usize, CompiledPostfixExpr>,
}

impl Clone for CompiledAbilityBundle {
    fn clone(&self) -> Self {
        let mut cloned = Self {
            abilities: self.abilities.clone(),
            global_modifiers: self.global_modifiers.clone(),
            global_templates: self.global_templates.clone(),
            compiled_global_templates: self.compiled_global_templates.clone(),
            global_target_aliases: self.global_target_aliases.clone(),
            global_alias_shadows_atomic: self.global_alias_shadows_atomic,
            modifier_status_types: self.modifier_status_types.clone(),
            modifier_can_dispel: self.modifier_can_dispel.clone(),
            modifier_index: self.modifier_index.clone(),
            modifier_flat: self.modifier_flat.clone(),
            modifier_defs_by_id: self.modifier_defs_by_id.clone(),
            modifier_id_by_ab_mod: self.modifier_id_by_ab_mod.clone(),
            global_modifier_ids: self.global_modifier_ids.clone(),
            flat_ability_count: self.flat_ability_count,
            flat_global_count: self.flat_global_count,
            template_index: self.template_index.clone(),
            postfix_cache: FxHashMap::default(),
        };
        cloned.rebuild_ptr_caches();
        cloned
    }
}

fn index_value_postfix(v: &Value, postfix_cache: &mut FxHashMap<usize, CompiledPostfixExpr>) {
    match v {
        Value::Array(arr) => {
            for item in arr {
                index_value_postfix(item, postfix_cache);
            }
        }
        Value::Object(map) => {
            if let Some(pe_val) = map.get("PostfixExpr") {
                let pe_ptr = pe_val as *const Value as usize;
                if !postfix_cache.contains_key(&pe_ptr) {
                    if let Ok(pe) = parse_postfix_expr(pe_val) {
                        postfix_cache.insert(pe_ptr, pe);
                    }
                }
            }
            for (k, val) in map {
                if k != "PostfixExpr" {
                    index_value_postfix(val, postfix_cache);
                }
            }
        }
        _ => {}
    }
}

fn index_pred_node_postfix(
    node: &CompiledPredNode,
    postfix_cache: &mut FxHashMap<usize, CompiledPostfixExpr>,
) {
    match node {
        CompiledPredNode::AlwaysTrue => {}
        CompiledPredNode::And { items, .. } | CompiledPredNode::Any { items, .. } => {
            for item in items.iter() {
                index_pred_node_postfix(item, postfix_cache);
            }
        }
        CompiledPredNode::Not { inner, .. } => index_pred_node_postfix(inner, postfix_cache),
        CompiledPredNode::Leaf { raw, .. } => index_value_postfix(raw, postfix_cache),
        CompiledPredNode::Raw(v) => index_value_postfix(v, postfix_cache),
    }
}

fn index_compiled_slice_postfix(
    tasks: &[CompiledTask],
    postfix_cache: &mut FxHashMap<usize, CompiledPostfixExpr>,
) {
    for t in tasks {
        match t {
            CompiledTask::Sequence(inner) => index_compiled_slice_postfix(inner, postfix_cache),
            CompiledTask::PredicateTaskList {
                pred,
                success,
                failed,
            } => {
                index_pred_node_postfix(pred, postfix_cache);
                index_compiled_slice_postfix(success, postfix_cache);
                index_compiled_slice_postfix(failed, postfix_cache);
            }
            CompiledTask::IncludeTemplate(_)
            | CompiledTask::ModifyDamageData(_)
            | CompiledTask::StackProperty(_)
            | CompiledTask::SetModifierDynamicValue(_) => {}
            CompiledTask::SetDynamicValue(s) => index_value_postfix(&s.raw, postfix_cache),
            CompiledTask::SetDynamicValueByAddValue(s) => {
                index_value_postfix(&s.raw, postfix_cache)
            }
            CompiledTask::DamageByAttackProperty(v) | CompiledTask::Raw(v) => {
                index_value_postfix(v, postfix_cache)
            }
        }
    }
}

fn index_slice_postfix(tasks: &[Value], postfix_cache: &mut FxHashMap<usize, CompiledPostfixExpr>) {
    for t in tasks {
        index_value_postfix(t, postfix_cache);
    }
}

fn index_modifier_caches(
    def: &ModifierDef,
    postfix_cache: &mut FxHashMap<usize, CompiledPostfixExpr>,
) {
    for cbs in def.callbacks_by_event.values() {
        for cb in cbs {
            index_slice_postfix(&cb.tasks, postfix_cache);
            index_compiled_slice_postfix(&cb.compiled_tasks, postfix_cache);
        }
    }
    for slot in &def.hot_callbacks {
        if let Some(cbs) = slot {
            for cb in cbs.iter() {
                index_slice_postfix(&cb.tasks, postfix_cache);
                index_compiled_slice_postfix(&cb.compiled_tasks, postfix_cache);
            }
        }
    }
    for w in def.on_property_change.iter() {
        for r in &w.ranges {
            index_slice_postfix(&r.on_enter, postfix_cache);
            index_slice_postfix(&r.on_change, postfix_cache);
            index_slice_postfix(&r.on_exit, postfix_cache);
            index_compiled_slice_postfix(&r.compiled_on_enter, postfix_cache);
            index_compiled_slice_postfix(&r.compiled_on_change, postfix_cache);
            index_compiled_slice_postfix(&r.compiled_on_exit, postfix_cache);
        }
    }
    for w in def.on_dynamic_value_change.iter() {
        for r in &w.ranges {
            index_slice_postfix(&r.on_enter, postfix_cache);
            index_slice_postfix(&r.on_change, postfix_cache);
            index_slice_postfix(&r.on_exit, postfix_cache);
            index_compiled_slice_postfix(&r.compiled_on_enter, postfix_cache);
            index_compiled_slice_postfix(&r.compiled_on_change, postfix_cache);
            index_compiled_slice_postfix(&r.compiled_on_exit, postfix_cache);
        }
    }
    for r in def.on_elation_point_change.iter() {
        index_slice_postfix(&r.on_enter, postfix_cache);
        index_slice_postfix(&r.on_change, postfix_cache);
        index_slice_postfix(&r.on_exit, postfix_cache);
        index_compiled_slice_postfix(&r.compiled_on_enter, postfix_cache);
        index_compiled_slice_postfix(&r.compiled_on_change, postfix_cache);
        index_compiled_slice_postfix(&r.compiled_on_exit, postfix_cache);
    }
    for sub in &def.sub_modifiers {
        if let Some(pred) = &sub.predicate {
            index_value_postfix(pred, postfix_cache);
        }
        if let Some(tt) = &sub.target_type {
            index_value_postfix(tt, postfix_cache);
        }
    }
    for t in def.task_list_templates.values() {
        index_slice_postfix(t, postfix_cache);
    }
    for t in def.compiled_templates.values() {
        index_compiled_slice_postfix(t, postfix_cache);
    }
}

impl CompiledAbilityBundle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild all pointer-keyed caches from live `Arc<[Value]>` / `Arc<[CompiledTask]>` / `Box<ModifierDef>` storage.
    pub fn rebuild_ptr_caches(&mut self) {
        self.postfix_cache.clear();
        for ab in self.abilities.values() {
            index_slice_postfix(&ab.on_start, &mut self.postfix_cache);
            index_slice_postfix(&ab.on_add, &mut self.postfix_cache);
            index_slice_postfix(&ab.on_insert_abort, &mut self.postfix_cache);
            index_compiled_slice_postfix(&ab.compiled_on_start, &mut self.postfix_cache);
            index_compiled_slice_postfix(&ab.compiled_on_add, &mut self.postfix_cache);
            index_compiled_slice_postfix(&ab.compiled_on_insert_abort, &mut self.postfix_cache);
            for t in ab.task_list_templates.values() {
                index_slice_postfix(t, &mut self.postfix_cache);
            }
            for t in ab.compiled_templates.values() {
                index_compiled_slice_postfix(t, &mut self.postfix_cache);
            }
            for mdef in ab.modifiers.values() {
                index_modifier_caches(mdef, &mut self.postfix_cache);
            }
        }
        for mdef in self.global_modifiers.values() {
            index_modifier_caches(mdef, &mut self.postfix_cache);
        }
        for def in &self.modifier_defs_by_id {
            index_modifier_caches(def, &mut self.postfix_cache);
        }
        for tasks in self.global_templates.values() {
            index_slice_postfix(tasks, &mut self.postfix_cache);
        }
        for tasks in self.compiled_global_templates.values() {
            index_compiled_slice_postfix(tasks, &mut self.postfix_cache);
        }
    }

    pub fn load_ability_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid ability JSON: {e}"))?;
        self.load_ability_value(name, &val);
        Ok(())
    }

    pub fn load_ability_value(&mut self, name: &str, val: &Value) {
        let def = AbilityDef::from_json(name, val);
        index_slice_postfix(&def.on_start, &mut self.postfix_cache);
        index_slice_postfix(&def.on_add, &mut self.postfix_cache);
        index_slice_postfix(&def.on_insert_abort, &mut self.postfix_cache);
        index_compiled_slice_postfix(&def.compiled_on_start, &mut self.postfix_cache);
        index_compiled_slice_postfix(&def.compiled_on_add, &mut self.postfix_cache);
        index_compiled_slice_postfix(&def.compiled_on_insert_abort, &mut self.postfix_cache);
        for t in def.task_list_templates.values() {
            index_slice_postfix(t, &mut self.postfix_cache);
        }
        for t in def.compiled_templates.values() {
            index_compiled_slice_postfix(t, &mut self.postfix_cache);
        }
        for mdef in def.modifiers.values() {
            index_modifier_caches(mdef, &mut self.postfix_cache);
        }
        let is_new_ability = !self.abilities.contains_key(name);
        if let Some(prev_ab) = self.abilities.get(name) {
            for old_m in prev_ab.modifiers.keys() {
                if !def.modifiers.contains_key(old_m)
                    && self.modifier_index.get(old_m).is_some_and(|o| o == name)
                {
                    self.modifier_flat.remove(old_m);
                }
            }
        }
        for (mname, mdef) in &def.modifiers {
            let key = (name.to_string(), mname.clone());
            let arc_def = Arc::new(mdef.clone());
            index_modifier_caches(&arc_def, &mut self.postfix_cache);
            let def_id = if let Some(&existing_id) = self.modifier_id_by_ab_mod.get(&key) {
                if let Some(slot) = self.modifier_defs_by_id.get_mut(existing_id as usize) {
                    *slot = Arc::clone(&arc_def);
                }
                existing_id
            } else {
                let id = self.modifier_defs_by_id.len() as u32;
                self.modifier_defs_by_id.push(Arc::clone(&arc_def));
                self.modifier_id_by_ab_mod.insert(key, id);
                id
            };
            let prev_owner = self.modifier_index.get(mname).map(String::as_str);
            match prev_owner {
                None => {
                    // Ability modifier shadows any global modifier with the same name.
                    self.modifier_index.insert(mname.clone(), name.to_string());
                    self.modifier_flat
                        .insert(mname.clone(), Some((def_id, arc_def)));
                }
                Some(owner) if owner == name => {
                    // Reloading the same ability: keep unique if not already marked ambiguous.
                    if let Some(slot) = self.modifier_flat.get_mut(mname) {
                        if slot.is_some() {
                            *slot = Some((def_id, arc_def));
                        }
                    } else {
                        self.modifier_flat
                            .insert(mname.clone(), Some((def_id, arc_def)));
                    }
                }
                Some(_) => {
                    // Defined in multiple abilities: fall back to exact multi-step lookup.
                    self.modifier_flat.insert(mname.clone(), None);
                }
            }
        }
        for tname in def.task_list_templates.keys() {
            self.template_index
                .entry(tname.clone())
                .or_insert_with(|| name.to_string());
        }
        self.abilities.insert(name.to_string(), def);
        if is_new_ability {
            self.flat_ability_count += 1;
        }
    }

    pub fn load_global_modifier_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid modifier JSON: {e}"))?;
        self.load_global_modifier_value(name, &val);
        Ok(())
    }

    pub fn load_global_modifier_value(&mut self, name: &str, val: &Value) {
        let def = ModifierDef::from_json(name, val);
        index_modifier_caches(&def, &mut self.postfix_cache);
        let is_new_global = !self.global_modifiers.contains_key(name);
        let arc_def = Arc::new(def.clone());
        index_modifier_caches(&arc_def, &mut self.postfix_cache);
        let def_id = if let Some(&existing_id) = self.global_modifier_ids.get(name) {
            if let Some(slot) = self.modifier_defs_by_id.get_mut(existing_id as usize) {
                *slot = Arc::clone(&arc_def);
            }
            existing_id
        } else {
            let id = self.modifier_defs_by_id.len() as u32;
            self.modifier_defs_by_id.push(Arc::clone(&arc_def));
            self.global_modifier_ids.insert(name.to_string(), id);
            id
        };
        if !self.modifier_index.contains_key(name) {
            self.modifier_flat
                .insert(name.to_string(), Some((def_id, arc_def)));
        }
        self.global_modifiers.insert(name.to_string(), def);
        if is_new_global {
            self.flat_global_count += 1;
        }
    }

    pub fn load_global_template_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid template JSON: {e}"))?;
        self.load_global_template_value(name, &val);
        Ok(())
    }

    pub fn load_global_template_slice(&mut self, name: &str, tasks: &[Value]) {
        let tasks_arc: Arc<[Value]> = Arc::from(tasks);
        let compiled = compile_task_list(&tasks_arc);
        index_slice_postfix(&tasks_arc, &mut self.postfix_cache);
        index_compiled_slice_postfix(&compiled, &mut self.postfix_cache);
        self.compiled_global_templates
            .insert(name.to_string(), compiled);
        self.global_templates.insert(name.to_string(), tasks_arc);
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
        let compiled = compile_task_list(&tasks);
        index_slice_postfix(&tasks, &mut self.postfix_cache);
        index_compiled_slice_postfix(&compiled, &mut self.postfix_cache);
        self.compiled_global_templates.insert(name.to_string(), compiled);
        self.global_templates.insert(name.to_string(), tasks);
    }

    pub fn load_global_target_alias_json(&mut self, name: &str, json_str: &str) -> Result<(), String> {
        let val: Value =
            serde_json::from_str(json_str).map_err(|e| format!("Invalid target alias JSON: {e}"))?;
        self.load_global_target_alias_value(name, &val);
        Ok(())
    }

    pub fn load_global_target_alias_value(&mut self, name: &str, val: &Value) {
        if matches!(
            name,
            "Caster"
                | "ParamEntity"
                | "ModifierOwnerEntity"
                | "ParamEntity2"
                | "AllEnemy"
                | "AllTeamMember"
                | "AllLightTeam"
                | "SkillTarget"
                | "AbilityTargetEntity"
                | "AttackTarget"
        ) {
            self.global_alias_shadows_atomic = true;
        }
        self.global_target_aliases.insert(name.to_string(), val.clone());
    }

    pub fn find_compiled_template(
        &self,
        tpl_name: &str,
        ability_name: &str,
        mod_name: Option<&str>,
    ) -> Option<(Arc<[Value]>, Arc<[CompiledTask]>)> {
        if let Some(mname) = mod_name {
            if let Some(mdef) = self.lookup_modifier(mname, ability_name) {
                if let (Some(t), Some(ct)) = (
                    mdef.task_list_templates.get(tpl_name),
                    mdef.compiled_templates.get(tpl_name),
                ) {
                    return Some((Arc::clone(t), Arc::clone(ct)));
                }
            }
        }
        if !ability_name.is_empty() {
            if let Some(ab) = self.abilities.get(ability_name) {
                if let (Some(t), Some(ct)) = (
                    ab.task_list_templates.get(tpl_name),
                    ab.compiled_templates.get(tpl_name),
                ) {
                    return Some((Arc::clone(t), Arc::clone(ct)));
                }
            }
        }
        if let (Some(t), Some(ct)) = (
            self.global_templates.get(tpl_name),
            self.compiled_global_templates.get(tpl_name),
        ) {
            return Some((Arc::clone(t), Arc::clone(ct)));
        }
        if let Some(owner_ab) = self.template_index.get(tpl_name) {
            if let Some(ab) = self.abilities.get(owner_ab) {
                if let (Some(t), Some(ct)) = (
                    ab.task_list_templates.get(tpl_name),
                    ab.compiled_templates.get(tpl_name),
                ) {
                    return Some((Arc::clone(t), Arc::clone(ct)));
                }
            }
        }
        None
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

    #[inline]
    pub fn get_modifier_by_id(&self, def_id: u32) -> Option<&ModifierDef> {
        self.modifier_defs_by_id
            .get(def_id as usize)
            .map(Arc::as_ref)
    }

    #[inline]
    pub fn lookup_modifier_with_id(
        &self,
        mod_name: &str,
        ability_name: &str,
    ) -> Option<(u32, &ModifierDef)> {
        if self.abilities.len() == self.flat_ability_count
            && self.global_modifiers.len() == self.flat_global_count
        {
            match self.modifier_flat.get(mod_name) {
                Some(Some((id, m))) => return Some((*id, m.as_ref())),
                None => return None,
                Some(None) => {
                    // Ambiguous modifier name: fall through to exact precedence search.
                }
            }
        }
        if !ability_name.is_empty() {
            if let Some(&id) = self
                .modifier_id_by_ab_mod
                .get(&(ability_name.to_string(), mod_name.to_string()))
            {
                if let Some(m) = self.get_modifier_by_id(id) {
                    return Some((id, m));
                }
            }
            if let Some(ab) = self.abilities.get(ability_name) {
                if let Some(m) = ab.modifiers.get(mod_name) {
                    return Some((u32::MAX, m));
                }
            }
        }
        if let Some(owner_ab) = self.modifier_index.get(mod_name) {
            if owner_ab != ability_name {
                if let Some(&id) = self
                    .modifier_id_by_ab_mod
                    .get(&(owner_ab.clone(), mod_name.to_string()))
                {
                    if let Some(m) = self.get_modifier_by_id(id) {
                        return Some((id, m));
                    }
                }
                if let Some(ab) = self.abilities.get(owner_ab) {
                    if let Some(m) = ab.modifiers.get(mod_name) {
                        return Some((u32::MAX, m));
                    }
                }
            }
        }
        if let Some(&id) = self.global_modifier_ids.get(mod_name) {
            if let Some(m) = self.get_modifier_by_id(id) {
                return Some((id, m));
            }
        }
        self.global_modifiers.get(mod_name).map(|m| (u32::MAX, m))
    }

    #[inline]
    pub fn lookup_instance_modifier(
        &self,
        def_id: u32,
        mod_name: &str,
        ref_name: &str,
        ability_name: &str,
    ) -> Option<&ModifierDef> {
        if def_id != u32::MAX
            && self.abilities.len() == self.flat_ability_count
            && self.global_modifiers.len() == self.flat_global_count
        {
            if let Some(m) = self.get_modifier_by_id(def_id) {
                return Some(m);
            }
        }
        self.lookup_modifier_with_ref(mod_name, ref_name, ability_name)
    }

    #[inline]
    pub fn lookup_modifier(&self, mod_name: &str, ability_name: &str) -> Option<&ModifierDef> {
        if self.abilities.len() == self.flat_ability_count
            && self.global_modifiers.len() == self.flat_global_count
        {
            match self.modifier_flat.get(mod_name) {
                Some(Some((_, m))) => return Some(m.as_ref()),
                None => return None,
                Some(None) => {
                    // Ambiguous modifier name: fall through to exact precedence search.
                }
            }
        }
        if !ability_name.is_empty() {
            if let Some(ab) = self.abilities.get(ability_name) {
                if let Some(m) = ab.modifiers.get(mod_name) {
                    return Some(m);
                }
            }
        }
        if let Some(owner_ab) = self.modifier_index.get(mod_name) {
            if owner_ab != ability_name {
                if let Some(ab) = self.abilities.get(owner_ab) {
                    if let Some(m) = ab.modifiers.get(mod_name) {
                        return Some(m);
                    }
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
    fn test_ptr_caches_populated_and_rebuilt_on_clone() {
        let raw = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.PredicateTaskList",
                    "Predicate": {
                        "$type": "RPG.GameCore.ByTargetAliveState",
                        "TargetType": {"$type": "RPG.GameCore.TargetAlias", "Alias": "Caster"},
                        "AliveStateMask": "Alive"
                    },
                    "SuccessTaskList": [
                        {"$type": "RPG.GameCore.SetDynamicValue", "DynamicKey": "X", "Value": 1}
                    ]
                }
            ]
        }"#;
        let mut bundle = CompiledAbilityBundle::new();
        bundle.load_ability_json("Ab_Ptr", raw).unwrap();
        let ab = bundle.abilities.get("Ab_Ptr").unwrap();
        assert!(matches!(
            ab.compiled_on_start.first(),
            Some(CompiledTask::PredicateTaskList { pred, success, .. })
                if matches!(
                    pred.as_ref(),
                    CompiledPredNode::Leaf {
                        pred: CompiledPred::TargetAliveState {
                            target: CompiledTargetAlias::Caster,
                            want_dead: false,
                            allow_limbo: false,
                            inverse: false
                        },
                        ..
                    }
                ) && success.len() == 1
        ));
        let cloned = bundle.clone();
        let cab = cloned.abilities.get("Ab_Ptr").unwrap();
        assert_eq!(cab.compiled_on_start.len(), 1);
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

    #[test]
    fn test_dynamic_float_spec_single_pass_and_sub_modifier_postfix_index() {
        let dyn_expr_json: Value = serde_json::json!({
            "IsDynamic": true,
            "PostfixExpr": {
                "OpCodes": "AQAR",
                "FixedValues": [],
                "DynamicHashes": [12345]
            }
        });
        let spec = DynamicFloatSpec::from_json(&dyn_expr_json, 9.0);
        assert_eq!(spec.eval(|h| if h == 12345 { 7.5 } else { 0.0 }, 0.0), 7.5);

        let fixed_nested: Value = serde_json::json!({
            "IsDynamic": false,
            "FixedValue": {"Value": 2.25},
            "PostfixExpr": {
                "OpCodes": "AQAR",
                "FixedValues": [],
                "DynamicHashes": [12345]
            }
        });
        assert_eq!(DynamicFloatSpec::from_json(&fixed_nested, 0.0).as_fixed(), Some(2.25));

        let raw = r#"{
            "Modifiers": {
                "M_Parent": {
                    "AdditionConfig": {
                        "SubModifierList": [
                            {
                                "Name": "M_Child",
                                "Predicate": {
                                    "$type": "RPG.GameCore.ByCompareDynamicValue",
                                    "CompareValue": {
                                        "IsDynamic": true,
                                        "PostfixExpr": {
                                            "OpCodes": "AAAR",
                                            "FixedValues": [{"Value": 3.0}],
                                            "DynamicHashes": []
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }
            }
        }"#;
        let mut bundle = CompiledAbilityBundle::new();
        bundle.load_ability_json("Ab_Sub", raw).unwrap();
        let mdef = bundle.lookup_modifier("M_Parent", "Ab_Sub").unwrap();
        let pe_ptr = mdef.sub_modifiers[0]
            .predicate
            .as_ref()
            .unwrap()
            .pointer("/CompareValue/PostfixExpr")
            .unwrap() as *const Value as usize;
        assert!(bundle.postfix_cache.contains_key(&pe_ptr));
    }

    #[test]
    fn test_flat_modifier_lookup_unique_ambiguous_global_and_direct_insert() {
        let mut bundle = CompiledAbilityBundle::new();
        bundle
            .load_ability_json(
                "Ab_A",
                r#"{"Modifiers": {"M_Unique": {"StatusType": "Buff"}, "M_Shared": {"StatusType": "Buff"}}}"#,
            )
            .unwrap();
        bundle
            .load_ability_json(
                "Ab_B",
                r#"{"Modifiers": {"M_Shared": {"StatusType": "Debuff"}}}"#,
            )
            .unwrap();
        bundle
            .load_global_modifier_json("M_Global", r#"{"StatusType": "Other"}"#)
            .unwrap();
        // Global modifier with same name as ability modifier must stay shadowed by ability.
        bundle
            .load_global_modifier_json("M_Unique", r#"{"StatusType": "Debuff"}"#)
            .unwrap();

        assert_eq!(bundle.lookup_modifier("M_Unique", "").unwrap().status_type, "Buff");
        assert_eq!(bundle.lookup_modifier("M_Unique", "Ab_B").unwrap().status_type, "Buff");
        assert_eq!(bundle.lookup_modifier("M_Shared", "Ab_A").unwrap().status_type, "Buff");
        assert_eq!(bundle.lookup_modifier("M_Shared", "Ab_B").unwrap().status_type, "Debuff");
        assert_eq!(bundle.lookup_modifier("M_Global", "Ab_A").unwrap().status_type, "Other");
        assert!(bundle.lookup_modifier("M_Missing", "Ab_A").is_none());

        // Direct mutation into `abilities` bypasses fast-miss shortcut safely.
        let mut direct_ab = AbilityDef::default();
        let mut direct_mod = ModifierDef::default();
        direct_mod.status_type = "Direct".to_string();
        direct_ab.modifiers.insert("M_Direct".to_string(), direct_mod);
        bundle.abilities.insert("Ab_Direct".to_string(), direct_ab);
        assert_eq!(
            bundle.lookup_modifier("M_Direct", "Ab_Direct").unwrap().status_type,
            "Direct"
        );
        assert_eq!(bundle.lookup_modifier("M_Unique", "Ab_B").unwrap().status_type, "Buff");

        // Fast-path JSON parsers parity
        let h_obj = serde_json::json!({"Hash": 42, "Value": "Ignored"});
        assert_eq!(parse_hash_from_value(&h_obj), Some(42));
        let s_obj = serde_json::json!({"RawString": "MyKey"});
        assert_eq!(parse_hash_from_value(&s_obj), Some(dotnet_hash("MyKey")));
        assert_eq!(extract_fixed_number(&serde_json::json!({"Value": 3.5}), 0.0), 3.5);
    }
}
