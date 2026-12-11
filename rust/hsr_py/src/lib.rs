//! PyO3 Python extension exposing `hsr_kernel` to `StarRail-Combat-Simulator`.

use ::hsr_kernel::damage::{self, CritMode, DamageBreakdown, DamageInput};
use ::hsr_kernel::expr::{self, CompiledPostfixExpr, HashResolver};
use ::hsr_kernel::priority_table::{self, ActionKind, ActionScheduleCategory, FollowUpPhase};
use ::hsr_kernel::scheduler::{
    ActionScheduler, PopResult, ScheduledActionIntent, SchedulerEntityInfo, SchedulerWorld,
};
use ::hsr_kernel::sp::SkillPointManager;
use ::hsr_kernel::status::{
    DurationTiming, ModifierOp, StackPolicy, StatModifier, StatType, StatusCategory,
    StatusInstance, StatusManager, StatusTagMask,
};
use ::hsr_kernel::entity::{Entity, EntityId};
use ::hsr_kernel::simulator::{ActorSkillSet, TurnSimulator, WaveSpec};
use ::hsr_kernel::vm::executor::{
    BattleEventBlueprint, BattleEventSkillMeta, BattleWorld, ElationSkillSpec, PendingInsertAction,
    ServantBlueprint, SkillPropertyOverride, SummonMonsterBlueprint,
};
use ::hsr_kernel::vm::ir::{CompiledAbilityBundle, StackingType};
use ::hsr_kernel::vm::modifier_engine::{AddModifierParams, ModifierEngine, VmModifierInstance};
use ::hsr_kernel::vm::predicates::eval_predicate;
use ::hsr_kernel::vm::target_alias::{resolve_target_alias, ExecutionContext};
use pyo3::exceptions::{PyKeyError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyMapping};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::HashMap;

#[pyfunction]
fn dotnet_hash(s: &str) -> i32 {
    expr::dotnet_hash(s)
}

#[pyclass(name = "CompiledPostfixExpr")]
#[derive(Clone)]
struct PyCompiledPostfixExpr {
    inner: CompiledPostfixExpr,
}

#[pymethods]
impl PyCompiledPostfixExpr {
    #[new]
    fn new(ops: Vec<u8>, fixed_values: Vec<f64>, dynamic_hashes: Vec<i32>) -> Self {
        Self {
            inner: CompiledPostfixExpr::new(ops, fixed_values, dynamic_hashes),
        }
    }

    #[staticmethod]
    fn from_base64(
        op_codes_b64: &str,
        fixed_values: Vec<f64>,
        dynamic_hashes: Vec<i32>,
    ) -> PyResult<Self> {
        let inner = CompiledPostfixExpr::from_base64(op_codes_b64, fixed_values, dynamic_hashes)
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        Ok(Self { inner })
    }

    #[getter]
    fn is_legacy(&self) -> bool {
        self.inner.is_legacy
    }

    #[getter]
    fn ops(&self) -> Vec<u8> {
        self.inner.ops.clone()
    }

    #[getter]
    fn fixed_values(&self) -> Vec<f64> {
        self.inner.fixed_values.clone()
    }

    #[getter]
    fn dynamic_hashes(&self) -> Vec<i32> {
        self.inner.dynamic_hashes.clone()
    }

    /// Evaluate expression against a Python dict (`dict[int, float]`) or callable (`Callable[[int], float]`).
    fn eval(&self, resolver: &Bound<'_, PyAny>) -> PyResult<f64> {
        eval_with_py_resolver(&self.inner, resolver)
    }
}

struct PyCallableResolver<'py> {
    obj: &'py Bound<'py, PyAny>,
    err: Option<PyErr>,
}

impl<'py> HashResolver for PyCallableResolver<'py> {
    #[inline]
    fn resolve(&mut self, hash: i32) -> f64 {
        if self.err.is_some() {
            return 0.0;
        }
        match self.obj.call1((hash,)) {
            Ok(v) => match v.extract::<f64>() {
                Ok(f) => f,
                Err(e) => {
                    self.err = Some(e);
                    0.0
                }
            },
            Err(e) => {
                self.err = Some(e);
                0.0
            }
        }
    }
}

struct PyDictResolver<'py> {
    dict: &'py Bound<'py, PyDict>,
    err: Option<PyErr>,
}

impl<'py> HashResolver for PyDictResolver<'py> {
    #[inline]
    fn resolve(&mut self, hash: i32) -> f64 {
        if self.err.is_some() {
            return 0.0;
        }
        match self.dict.get_item(hash) {
            Ok(Some(v)) => match v.extract::<f64>() {
                Ok(f) => f,
                Err(e) => {
                    self.err = Some(e);
                    0.0
                }
            },
            Ok(None) => 0.0,
            Err(e) => {
                self.err = Some(e);
                0.0
            }
        }
    }
}

struct PyMappingResolver<'py> {
    mapping: &'py Bound<'py, PyMapping>,
    err: Option<PyErr>,
}

impl<'py> HashResolver for PyMappingResolver<'py> {
    #[inline]
    fn resolve(&mut self, hash: i32) -> f64 {
        if self.err.is_some() {
            return 0.0;
        }
        match self.mapping.get_item(hash) {
            Ok(v) => match v.extract::<f64>() {
                Ok(f) => f,
                Err(e) => {
                    self.err = Some(e);
                    0.0
                }
            },
            Err(e) if e.is_instance_of::<PyKeyError>(self.mapping.py()) => 0.0,
            Err(e) => {
                self.err = Some(e);
                0.0
            }
        }
    }
}

fn map_expr_err(e: expr::ExprError) -> PyErr {
    match e {
        expr::ExprError::UnknownBuiltinHash(_) => PyKeyError::new_err(e.to_string()),
        _ => PyValueError::new_err(e.to_string()),
    }
}

fn eval_with_py_resolver(
    compiled: &CompiledPostfixExpr,
    resolver: &Bound<'_, PyAny>,
) -> PyResult<f64> {
    if let Ok(dict) = resolver.downcast::<PyDict>() {
        let mut r = PyDictResolver { dict, err: None };
        let val = expr::eval_compiled_expr(compiled, &mut r).map_err(map_expr_err)?;
        if let Some(e) = r.err {
            return Err(e);
        }
        return Ok(val);
    }
    if resolver.is_callable() {
        let mut r = PyCallableResolver {
            obj: resolver,
            err: None,
        };
        let val = expr::eval_compiled_expr(compiled, &mut r).map_err(map_expr_err)?;
        if let Some(e) = r.err {
            return Err(e);
        }
        return Ok(val);
    }
    if let Ok(mapping) = resolver.downcast::<PyMapping>() {
        let mut r = PyMappingResolver { mapping, err: None };
        let val = expr::eval_compiled_expr(compiled, &mut r).map_err(map_expr_err)?;
        if let Some(e) = r.err {
            return Err(e);
        }
        return Ok(val);
    }
    Err(PyValueError::new_err(
        "resolver must be a dict, Mapping, or callable",
    ))
}

#[pyfunction]
fn eval_compiled_expr(
    expr_obj: &PyCompiledPostfixExpr,
    resolver: &Bound<'_, PyAny>,
) -> PyResult<f64> {
    eval_with_py_resolver(&expr_obj.inner, resolver)
}

/// Batch-evaluate N iterations of a `CompiledPostfixExpr` with a pure Rust `FxHashMap`
/// (benchmark helper demonstrating zero-FFI inner-loop speed).
#[pyfunction]
fn bench_eval_expr(
    expr_obj: &PyCompiledPostfixExpr,
    vars: HashMap<i32, f64>,
    iterations: usize,
) -> PyResult<f64> {
    let mut fx: FxHashMap<i32, f64> = vars.into_iter().collect();
    let mut acc = 0.0;
    for _ in 0..iterations {
        acc += expr::eval_compiled_expr(&expr_obj.inner, &mut fx).map_err(map_expr_err)?;
    }
    Ok(acc)
}

#[pyfunction]
#[pyo3(signature = (key=None, overrides=None, fallback_preempt=false, fallback_immediate_priority=10))]
fn resolve_priority_rank(
    key: Option<&str>,
    overrides: Option<HashMap<String, String>>,
    fallback_preempt: bool,
    fallback_immediate_priority: i32,
) -> i32 {
    let ov = overrides.unwrap_or_default();
    priority_table::resolve_priority_rank(key, &ov, fallback_preempt, fallback_immediate_priority)
}

#[pyfunction]
#[pyo3(signature = (key=None, overrides=None))]
fn is_deathrattle_priority_key(
    key: Option<&str>,
    overrides: Option<HashMap<String, String>>,
) -> bool {
    priority_table::is_deathrattle_priority_key(key, overrides.as_ref())
}

#[pyfunction]
#[pyo3(signature = (key=None, overrides=None))]
fn is_summon_priority_key(
    key: Option<&str>,
    overrides: Option<HashMap<String, String>>,
) -> bool {
    priority_table::is_summon_priority_key(key, overrides.as_ref())
}

#[pyclass(name = "SkillPointManager")]
struct PySkillPointManager {
    inner: SkillPointManager,
}

#[pymethods]
impl PySkillPointManager {
    #[new]
    #[pyo3(signature = (initial_sp=3, max_sp=5, record_history=true))]
    fn new(initial_sp: i32, max_sp: i32, record_history: bool) -> Self {
        Self {
            inner: SkillPointManager::new(initial_sp, max_sp, record_history),
        }
    }

    #[getter]
    fn current_sp(&self) -> i32 {
        self.inner.current_sp
    }

    #[getter]
    fn max_sp(&self) -> i32 {
        self.inner.max_sp
    }

    #[getter]
    fn total_generated(&self) -> i32 {
        self.inner.total_generated
    }

    #[getter]
    fn total_consumed(&self) -> i32 {
        self.inner.total_consumed
    }

    #[getter]
    fn total_wasted(&self) -> i32 {
        self.inner.total_wasted
    }

    fn set_max_sp(&mut self, new_max: i32) {
        self.inner.set_max_sp(new_max);
    }

    #[pyo3(signature = (cost=1))]
    fn can_consume(&self, cost: i32) -> bool {
        self.inner.can_consume(cost)
    }

    #[pyo3(signature = (cost, actor_name, action_desc="施放战技", current_av=0.0))]
    fn consume(&mut self, cost: i32, actor_name: &str, action_desc: &str, current_av: f64) -> bool {
        self.inner.consume(cost, actor_name, action_desc, current_av)
    }

    #[pyo3(signature = (amount, actor_name, action_desc="施放普攻", current_av=0.0))]
    fn generate(&mut self, amount: i32, actor_name: &str, action_desc: &str, current_av: f64) -> i32 {
        self.inner.generate(amount, actor_name, action_desc, current_av)
    }
}

#[pyclass(name = "DamageBreakdown")]
#[derive(Clone)]
struct PyDamageBreakdown {
    inner: DamageBreakdown,
}

#[pymethods]
impl PyDamageBreakdown {
    #[getter]
    fn base_dmg(&self) -> f64 { self.inner.base_dmg }
    #[getter]
    fn crit_mult(&self) -> f64 { self.inner.crit_mult }
    #[getter]
    fn is_crit(&self) -> bool { self.inner.is_crit }
    #[getter]
    fn dmg_boost_mult(&self) -> f64 { self.inner.dmg_boost_mult }
    #[getter]
    fn def_mult(&self) -> f64 { self.inner.def_mult }
    #[getter]
    fn res_mult(&self) -> f64 { self.inner.res_mult }
    #[getter]
    fn vuln_mult(&self) -> f64 { self.inner.vuln_mult }
    #[getter]
    fn reduction_mult(&self) -> f64 { self.inner.reduction_mult }
    #[getter]
    fn barrier_mult(&self) -> f64 { self.inner.barrier_mult }
    #[getter]
    fn fatigue_mult(&self) -> f64 { self.inner.fatigue_mult }
    #[getter]
    fn final_damage(&self) -> f64 { self.inner.final_damage }
    #[getter]
    fn punchline_mult(&self) -> f64 { self.inner.punchline_mult }
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (
    base_stat,
    skill_multiplier,
    flat_damage=0.0,
    attacker_level=80,
    target_level=90,
    target_is_enemy=true,
    attacker_is_enemy=false,
    target_def_override=None,
    target_base_res=0.20,
    target_is_broken=false,
    toughness_dmg_reduction=0.10,
    in_deathrattle_bypass=false,
    crit_rate=0.05,
    crit_dmg=0.50,
    force_crit=None,
    crit_mode="sample",
    crit_roll=0.99,
    dmg_boost=0.0,
    target_def_shred=0.0,
    attacker_def_ignore=0.0,
    res_pen=0.0,
    vuln=0.0,
    is_true_damage=false,
    ignore_dmg_boost=false,
    damage_tag="",
    is_elation_dmg=false,
    elation_val=0.0,
    elation_extra_val=0.0,
    elation_point_num=0.0,
    barrier_guarded=false,
    target_damage_reduction=0.0,
    fatigue=0.0,
    min_fatigue_ratio=0.2,
))]
fn calculate_damage(
    base_stat: f64,
    skill_multiplier: f64,
    flat_damage: f64,
    attacker_level: i32,
    target_level: i32,
    target_is_enemy: bool,
    attacker_is_enemy: bool,
    target_def_override: Option<f64>,
    target_base_res: f64,
    target_is_broken: bool,
    toughness_dmg_reduction: f64,
    in_deathrattle_bypass: bool,
    crit_rate: f64,
    crit_dmg: f64,
    force_crit: Option<bool>,
    crit_mode: &str,
    crit_roll: f64,
    dmg_boost: f64,
    target_def_shred: f64,
    attacker_def_ignore: f64,
    res_pen: f64,
    vuln: f64,
    is_true_damage: bool,
    ignore_dmg_boost: bool,
    damage_tag: &str,
    is_elation_dmg: bool,
    elation_val: f64,
    elation_extra_val: f64,
    elation_point_num: f64,
    barrier_guarded: bool,
    target_damage_reduction: f64,
    fatigue: f64,
    min_fatigue_ratio: f64,
) -> PyDamageBreakdown {
    let cm = match crit_mode {
        "expected" => CritMode::Expected,
        "always" => CritMode::Always,
        "never" => CritMode::Never,
        _ => CritMode::Sample,
    };
    let inp = DamageInput {
        base_stat,
        skill_multiplier,
        flat_damage,
        attacker_level,
        target_level,
        target_is_enemy,
        attacker_is_enemy,
        target_def_override,
        target_base_res,
        target_is_broken,
        toughness_dmg_reduction,
        in_deathrattle_bypass,
        crit_rate,
        crit_dmg,
        force_crit,
        crit_mode: cm,
        crit_roll,
        dmg_boost,
        target_def_shred,
        attacker_def_ignore,
        res_pen,
        vuln,
        is_true_damage,
        ignore_dmg_boost,
        damage_type: priority_table::DamageType::from_tag(damage_tag),
        is_elation_dmg,
        elation_val,
        elation_extra_val,
        elation_point_num,
        barrier_guarded,
        target_damage_reduction,
        fatigue,
        min_fatigue_ratio,
    };
    PyDamageBreakdown {
        inner: damage::calculate_damage(&inp),
    }
}

#[pyclass(name = "StatusManager")]
struct PyStatusManager {
    inner: StatusManager,
}

#[pymethods]
impl PyStatusManager {
    #[new]
    fn new() -> Self {
        Self {
            inner: StatusManager::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        id,
        source_name,
        target_name,
        modifiers,
        duration=Some(1),
        timing="TARGET_TURN_END",
        stacks=1,
        max_stacks=1,
        stack_policy="REPLACE",
        skip_current_clock=false,
        category="buff",
        tags=vec![],
        parent_key=None,
        parent_target_name=None,
    ))]
    fn add_status(
        &mut self,
        id: String,
        source_name: String,
        target_name: String,
        modifiers: Vec<(String, String, f64)>,
        duration: Option<i32>,
        timing: &str,
        stacks: i32,
        max_stacks: i32,
        stack_policy: &str,
        skip_current_clock: bool,
        category: &str,
        tags: Vec<String>,
        parent_key: Option<String>,
        parent_target_name: Option<String>,
    ) -> PyResult<Option<u64>> {
        let mut parsed_mods = Vec::with_capacity(modifiers.len());
        for (stat_s, op_s, val) in modifiers {
            let stat = StatType::from_str_name(&stat_s)
                .ok_or_else(|| PyValueError::new_err(format!("unknown StatType: {stat_s}")))?;
            let op = match op_s.as_str() {
                "PERCENT" | "percent" => ModifierOp::Percent,
                _ => ModifierOp::Add,
            };
            parsed_mods.push(StatModifier { stat, op, value: val });
        }
        let dt = match timing {
            "TARGET_TURN_START" => DurationTiming::TargetTurnStart,
            "CASTER_TURN_END" => DurationTiming::CasterTurnEnd,
            "CASTER_TURN_START" => DurationTiming::CasterTurnStart,
            _ => DurationTiming::TargetTurnEnd,
        };
        let sp = match stack_policy {
            "REFRESH" => StackPolicy::Refresh,
            "STACK" => StackPolicy::Stack,
            "INDEPENDENT" => StackPolicy::Independent,
            _ => StackPolicy::Replace,
        };
        let tag_mask = StatusTagMask::from_tags(tags.iter().map(|s| s.as_str()));
        let inst = StatusInstance {
            uid: 0,
            name: id.clone(),
            id,
            source_name,
            target_name,
            duration,
            timing: dt,
            modifiers: parsed_mods,
            stacks,
            max_stacks,
            stack_policy: sp,
            skip_current_clock,
            category: StatusCategory::from_str_lossy(category),
            tags: tag_mask,
            parent_key,
            parent_target_name,
        };
        self.inner
            .add_status(inst)
            .map_err(|e| PyValueError::new_err(e.to_string()))
    }

    fn has_status(&self, target_name: &str, status_id: &str) -> bool {
        self.inner.has_status(target_name, status_id)
    }

    fn remove_status(&mut self, target_name: &str, status_id: &str) -> usize {
        self.inner.remove_status(target_name, status_id).len()
    }

    fn tick_on_turn_begin(&mut self, actor_name: &str) -> usize {
        self.inner.tick_on_turn_begin(actor_name).len()
    }

    fn tick_on_turn_end(&mut self, actor_name: &str) -> usize {
        self.inner.tick_on_turn_end(actor_name).len()
    }

    #[pyo3(signature = (entity_name, base_val, stat_type, white_base=0.0, exclude_tags=vec![], category=None, snap=true))]
    fn calculate_stat(
        &self,
        entity_name: &str,
        base_val: f64,
        stat_type: &str,
        white_base: f64,
        exclude_tags: Vec<String>,
        category: Option<&str>,
        snap: bool,
    ) -> PyResult<f64> {
        let st = StatType::from_str_name(stat_type)
            .ok_or_else(|| PyValueError::new_err(format!("unknown StatType: {stat_type}")))?;
        let ex = StatusTagMask::from_tags(exclude_tags.iter().map(|s| s.as_str()));
        let cat = category.map(StatusCategory::from_str_lossy);
        Ok(self
            .inner
            .calculate_stat(entity_name, base_val, st, white_base, ex, cat, snap, (0.0, 0.0)))
    }
}

struct VecSchedulerWorld {
    entities: Vec<SchedulerEntityInfo>,
    wave_ready: bool,
}

impl SchedulerWorld for VecSchedulerWorld {
    fn entities(&self) -> &[SchedulerEntityInfo] {
        &self.entities
    }
    fn is_next_wave_ready_for_transition(&self) -> bool {
        self.wave_ready
    }
}

#[pyclass(name = "ActionScheduler")]
struct PyActionScheduler {
    inner: ActionScheduler,
    world: VecSchedulerWorld,
}

#[pymethods]
impl PyActionScheduler {
    #[new]
    fn new() -> Self {
        Self {
            inner: ActionScheduler::new(),
            world: VecSchedulerWorld {
                entities: Vec::new(),
                wave_ready: false,
            },
        }
    }

    #[pyo3(signature = (name, is_enemy=false, is_alive=true, in_deathrattle_limbo=false, follow_up_phase=None))]
    fn add_entity(
        &mut self,
        name: String,
        is_enemy: bool,
        is_alive: bool,
        in_deathrattle_limbo: bool,
        follow_up_phase: Option<&str>,
    ) {
        let phase = match follow_up_phase {
            Some("FAST") => Some(FollowUpPhase::Fast),
            Some("NORMAL") => Some(FollowUpPhase::Normal),
            Some("SLOW") => Some(FollowUpPhase::Slow),
            Some("COUNTER") => Some(FollowUpPhase::Counter),
            _ => None,
        };
        self.world.entities.push(SchedulerEntityInfo {
            name,
            avatar_id: 0,
            is_enemy,
            is_countdown: false,
            is_battle_event: false,
            is_unselectable: false,
            is_alive,
            in_deathrattle_limbo,
            pending_deathrattle_actions: 0,
            follow_up_phase: phase,
            master_name: None,
        });
    }

    fn set_wave_ready(&mut self, ready: bool) {
        self.world.wave_ready = ready;
    }

    fn set_continuous_action_hold(&mut self, held: bool) {
        self.inner.hold_depth = if held { 1 } else { 0 };
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        payload_id,
        actor_id,
        category="FOLLOW_UP",
        phase="NORMAL",
        priority_key=None,
        allow_limbo=false,
        abort_on_wave_clear=false,
    ))]
    fn enqueue(
        &mut self,
        payload_id: u64,
        actor_id: String,
        category: &str,
        phase: &str,
        priority_key: Option<String>,
        allow_limbo: bool,
        abort_on_wave_clear: bool,
    ) -> u64 {
        let cat = match category {
            "IMMEDIATE_EXTRA_TURN" => ActionScheduleCategory::ImmediateExtraTurn,
            "ULTIMATE" => ActionScheduleCategory::Ultimate,
            "AUTO_SKILL" => ActionScheduleCategory::AutoSkill,
            "ELATION_SKILL" => ActionScheduleCategory::ElationSkill,
            "RESERVED_EXTRA_TURN" => ActionScheduleCategory::ReservedExtraTurn,
            "VOYAGE_EXTRA_TURN" => ActionScheduleCategory::VoyageExtraTurn,
            _ => ActionScheduleCategory::FollowUp,
        };
        let ph = match phase {
            "FAST" => FollowUpPhase::Fast,
            "SLOW" => FollowUpPhase::Slow,
            "COUNTER" => FollowUpPhase::Counter,
            _ => FollowUpPhase::Normal,
        };
        self.inner.enqueue(
            &self.world,
            ScheduledActionIntent {
                payload_id,
                actor_id,
                name: format!("Intent_{payload_id}"),
                category: cat,
                phase: ph,
                action_kind: ActionKind::FollowUp,
                skill_id: 0,
                enqueue_seq: 0,
                publish_execute_event: true,
                preempt_follow_up: false,
                immediate_priority: 10,
                priority_key,
                allow_limbo,
                abort_on_wave_clear,
                has_dead_abort: false,
            },
        )
    }

    fn commit_staging_wave(&mut self) {
        self.inner.commit_staging_wave(&self.world);
    }

    /// Returns `(status, payload_id, actor_id)` where `status` is `"INTENT"`, `"BLOCKED"`, or `"EMPTY"`.
    fn pop_next_intent(&mut self) -> (String, Option<u64>, Option<String>) {
        match self.inner.pop_next_intent(&self.world) {
            PopResult::Intent(it) => ("INTENT".to_string(), Some(it.payload_id), Some(it.actor_id)),
            PopResult::Blocked => ("BLOCKED".to_string(), None, None),
            PopResult::Empty => ("EMPTY".to_string(), None, None),
        }
    }
}

#[pyclass(name = "CompiledAbilityBundle")]
struct PyCompiledAbilityBundle {
    inner: CompiledAbilityBundle,
}

#[pymethods]
impl PyCompiledAbilityBundle {
    #[new]
    fn new() -> Self {
        Self {
            inner: CompiledAbilityBundle::new(),
        }
    }

    fn load_ability_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .load_ability_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    fn load_global_modifier_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .load_global_modifier_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    #[getter]
    fn ability_count(&self) -> usize {
        self.inner.abilities.len()
    }

    fn modifier_count(&self, ability_name: &str) -> usize {
        self.inner
            .abilities
            .get(ability_name)
            .map(|a| a.modifiers.len())
            .unwrap_or(0)
    }
}

#[pyclass(name = "ModifierEngine")]
struct PyModifierEngine {
    inner: ModifierEngine,
}

#[pymethods]
impl PyModifierEngine {
    #[new]
    fn new() -> Self {
        Self {
            inner: ModifierEngine::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        bundle,
        owner_id,
        caster_id,
        mod_name,
        ability_name="",
        reference_mod_name="",
        life_time=None,
        count=None,
        max_layer=None,
        is_layer_add=false,
        current_turn_entity=None,
        current_turn_id=0,
    ))]
    fn add_modifier(
        &mut self,
        bundle: &PyCompiledAbilityBundle,
        owner_id: &str,
        caster_id: &str,
        mod_name: &str,
        ability_name: &str,
        reference_mod_name: &str,
        life_time: Option<f64>,
        count: Option<i32>,
        max_layer: Option<i32>,
        is_layer_add: bool,
        current_turn_entity: Option<&str>,
        current_turn_id: i64,
    ) -> Option<(u64, bool)> {
        let out = self.inner.add_modifier(
            &bundle.inner,
            AddModifierParams {
                owner_id,
                caster_id,
                mod_name,
                ability_name,
                reference_mod_name,
                life_time,
                count,
                max_layer,
                halo_parent_uid: None,
                resolved_dynamics: FxHashMap::default(),
                custom_strings: FxHashMap::default(),
                is_layer_add,
                current_turn_entity,
                current_turn_id,
            },
            |_| 0.0,
        )?;
        Some((out.uid, out.is_new))
    }

    #[pyo3(signature = (uid, prop_name, value, is_convert=false, is_refresh=false))]
    fn stack_property(
        &mut self,
        uid: u64,
        prop_name: &str,
        value: f64,
        is_convert: bool,
        is_refresh: bool,
    ) {
        self.inner
            .stack_property(uid, prop_name, value, is_convert, is_refresh);
    }

    #[pyo3(signature = (entity_name, stat_type, exclude_transfers=false, category=None, is_enemy=false))]
    fn get_stat_sums(
        &mut self,
        entity_name: &str,
        stat_type: &str,
        exclude_transfers: bool,
        category: Option<&str>,
        is_enemy: bool,
    ) -> PyResult<(f64, f64)> {
        let st = StatType::from_str_name(stat_type)
            .ok_or_else(|| PyValueError::new_err(format!("unknown StatType: {stat_type}")))?;
        let cat = category.map(StatusCategory::from_str_lossy);
        Ok(self
            .inner
            .get_stat_sums(entity_name, st, exclude_transfers, cat, is_enemy))
    }

    #[pyo3(signature = (owner_id, name, caster_id=None))]
    fn has_modifier(&self, owner_id: &str, name: &str, caster_id: Option<&str>) -> bool {
        self.inner.has_modifier(owner_id, name, caster_id)
    }

    fn get_layer(&self, uid: u64) -> Option<i32> {
        self.inner.get_modifier(uid).map(|m| m.layer)
    }

    fn destroy_modifier(&mut self, bundle: &PyCompiledAbilityBundle, uid: u64) -> Vec<u64> {
        self.inner.destroy_modifier(&bundle.inner, uid)
    }

    #[pyo3(signature = (bundle, moment, actor_id, current_turn_id=0))]
    fn tick_life_step(
        &mut self,
        bundle: &PyCompiledAbilityBundle,
        moment: &str,
        actor_id: &str,
        current_turn_id: i64,
    ) -> Vec<u64> {
        self.inner
            .tick_life_step(&bundle.inner, moment, actor_id, current_turn_id)
    }

    #[pyo3(signature = (bundle, event_name, owner_id=None))]
    fn collect_event_callbacks(
        &self,
        bundle: &PyCompiledAbilityBundle,
        event_name: &str,
        owner_id: Option<&str>,
    ) -> Vec<(i32, u64, String, String)> {
        self.inner
            .collect_event_callbacks(&bundle.inner, event_name, owner_id, None, None, None, None, None)
            .into_iter()
            .map(|c| (c.priority, c.mod_uid, c.mod_name, c.ability_name))
            .collect()
    }
}

#[pyclass(name = "BattleWorld")]
struct PyBattleWorld {
    inner: BattleWorld,
    next_eid: u32,
}

#[pymethods]
impl PyBattleWorld {
    #[new]
    #[pyo3(signature = (crit_mode="expected"))]
    fn new(crit_mode: &str) -> Self {
        let mut w = BattleWorld::new();
        w.crit_mode = match crit_mode {
            "always" => CritMode::Always,
            "never" => CritMode::Never,
            "sample" => CritMode::Sample,
            _ => CritMode::Expected,
        };
        Self { inner: w, next_eid: 1 }
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        name,
        base_speed=100.0,
        max_hp=3000.0,
        is_enemy=false,
        base_atk=1000.0,
        base_white_atk=0.0,
        base_crit_rate=0.05,
        base_crit_dmg=0.50,
        level=80,
        element="",
        weaknesses=vec![],
        max_toughness=0.0,
        max_energy=120.0,
        is_memosprite=false,
        master_name=None,
    ))]
    fn add_entity(
        &mut self,
        name: String,
        base_speed: f64,
        max_hp: f64,
        is_enemy: bool,
        base_atk: f64,
        base_white_atk: f64,
        base_crit_rate: f64,
        base_crit_dmg: f64,
        level: i32,
        element: &str,
        weaknesses: Vec<String>,
        max_toughness: f64,
        max_energy: f64,
        is_memosprite: bool,
        master_name: Option<String>,
    ) {
        let eid = EntityId(self.next_eid);
        self.next_eid += 1;
        let mut e = Entity::new(eid, name, base_speed, max_hp, is_enemy);
        e.base_atk = base_atk;
        e.base_white_atk = base_white_atk;
        e.base_crit_rate = base_crit_rate;
        e.base_crit_dmg = base_crit_dmg;
        e.level = level;
        e.element = element.to_string();
        e.weaknesses = weaknesses;
        e.max_toughness = max_toughness;
        e.current_toughness = max_toughness;
        e.max_energy = max_energy;
        e.is_memosprite = is_memosprite;
        e.master_name = master_name;
        self.inner.add_entity(e);
    }

    fn load_ability_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .bundle_mut()
            .load_ability_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    #[pyo3(signature = (alias, caster_id, ability_targets=vec![]))]
    fn resolve_target_alias(
        &mut self,
        alias: &str,
        caster_id: &str,
        ability_targets: Vec<String>,
    ) -> Vec<String> {
        self.inner.sync_views();
        let mut ctx = ExecutionContext::new(caster_id, "");
        ctx.ability_target_ids = ability_targets;
        resolve_target_alias(&self.inner, alias, &ctx)
    }

    #[pyo3(signature = (pred_json, caster_id, ability_targets=vec![]))]
    fn eval_predicate_json(
        &mut self,
        pred_json: &str,
        caster_id: &str,
        ability_targets: Vec<String>,
    ) -> PyResult<bool> {
        self.inner.sync_views();
        let val: serde_json::Value = serde_json::from_str(pred_json)
            .map_err(|e| PyValueError::new_err(format!("invalid predicate json: {e}")))?;
        let mut ctx = ExecutionContext::new(caster_id, "");
        ctx.ability_target_ids = ability_targets;
        eval_predicate(&self.inner, Some(&val), &ctx).map_err(PyValueError::new_err)
    }

    #[pyo3(signature = (ability_name, caster_id, ability_targets=vec![], skill_type="Skill", attack_type="Skill", phase="OnStart"))]
    fn execute_ability(
        &mut self,
        ability_name: &str,
        caster_id: &str,
        ability_targets: Vec<String>,
        skill_type: &str,
        attack_type: &str,
        phase: &str,
    ) -> PyResult<()> {
        let mut ctx = ExecutionContext::new(caster_id, ability_name);
        ctx.ability_target_ids = ability_targets;
        ctx.current_skill_type = skill_type.to_string();
        ctx.current_attack_type = attack_type.to_string();
        self.inner
            .execute_ability(ability_name, ctx, phase)
            .map_err(PyValueError::new_err)
    }

    fn bench_execute_ability(
        &mut self,
        ability_name: &str,
        caster_id: &str,
        ability_targets: Vec<String>,
        iterations: usize,
    ) -> PyResult<f64> {
        for _ in 0..iterations {
            let mut ctx = ExecutionContext::new(caster_id, ability_name);
            ctx.ability_target_ids = ability_targets.clone();
            ctx.current_skill_type = "Skill".to_string();
            self.inner
                .execute_ability(ability_name, ctx, "OnStart")
                .map_err(PyValueError::new_err)?;
        }
        Ok(self.inner.damage_log.iter().map(|r| r.breakdown.final_damage).sum())
    }

    #[getter]
    fn current_sp(&self) -> i32 {
        self.inner.sp.current_sp
    }

    #[getter]
    fn damage_count(&self) -> usize {
        self.inner.damage_log.len()
    }

    #[getter]
    fn total_damage(&self) -> f64 {
        self.inner.damage_log.iter().map(|r| r.breakdown.final_damage).sum()
    }

    #[getter]
    fn task_count(&self) -> u64 {
        self.inner.task_count
    }

    fn entity_hp(&self, name: &str) -> Option<f64> {
        self.inner.get_entity(name).map(|e| e.current_hp)
    }

    fn entity_energy(&self, name: &str) -> Option<f64> {
        self.inner.get_entity(name).map(|e| e.energy)
    }

    fn entity_toughness(&self, name: &str) -> Option<f64> {
        self.inner.get_entity(name).map(|e| e.current_toughness)
    }

    fn has_modifier(&self, owner: &str, name: &str) -> bool {
        self.inner.modifier_engine.has_modifier(owner, name, None)
    }
}

#[pyclass(name = "TurnSimulator")]
#[derive(Clone)]
struct PyTurnSimulator {
    inner: TurnSimulator,
    next_eid: u32,
}

#[pymethods]
impl PyTurnSimulator {
    #[new]
    #[pyo3(signature = (crit_mode="expected", auto_ult=true, initial_sp=3, max_sp=5))]
    fn new(crit_mode: &str, auto_ult: bool, initial_sp: i32, max_sp: i32) -> Self {
        let mut sim = TurnSimulator::new();
        sim.auto_ult = auto_ult;
        sim.world.sp = SkillPointManager::new(initial_sp, max_sp, false);
        sim.world.crit_mode = match crit_mode {
            "always" => CritMode::Always,
            "never" => CritMode::Never,
            "sample" => CritMode::Sample,
            _ => CritMode::Expected,
        };
        Self {
            inner: sim,
            next_eid: 1,
        }
    }

    fn load_ability_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .world
            .bundle_mut()
            .load_ability_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    fn load_global_modifier_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .world
            .bundle_mut()
            .load_global_modifier_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    fn load_global_template_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .world
            .bundle_mut()
            .load_global_template_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    fn load_global_target_alias_json(&mut self, name: &str, json_str: &str) -> PyResult<()> {
        self.inner
            .world
            .bundle_mut()
            .load_global_target_alias_json(name, json_str)
            .map_err(PyValueError::new_err)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        name,
        avatar_id=0,
        monster_id=0,
        monster_template_id=0,
        monster_rank="",
        monster_phase=1,
        max_phase=1,
        avatar_base_type="",
        base_def=600.0,
        base_white_hp=0.0,
        base_white_speed=0.0,
        base_white_def=0.0,
        base_outgoing_healing=0.0,
        base_effect_res=0.10,
        base_effect_hit_rate=0.0,
        base_break_effect=0.0,
        base_err=1.0,
        base_dmg_boost=0.0,
        base_elem_dmg_boost=0.0,
        base_elation=0.0,
        toughness_dmg_reduction=0.10,
        is_boss=false,
        is_countdown=false,
        is_battle_event=false,
        is_unselectable=false,
        is_memosprite=false,
        is_stage_controller=false,
        have_action_delay=true,
        uses_special_sp=false,
        master_name=None,
        damage_res=None,
        reinit_zero_props=None,
        custom_value_tag_hashes=None,
        damaging_control_skills=None,
    ))]
    fn configure_entity_meta(
        &mut self,
        name: &str,
        avatar_id: u32,
        monster_id: i32,
        monster_template_id: i32,
        monster_rank: &str,
        monster_phase: i32,
        max_phase: i32,
        avatar_base_type: &str,
        base_def: f64,
        base_white_hp: f64,
        base_white_speed: f64,
        base_white_def: f64,
        base_outgoing_healing: f64,
        base_effect_res: f64,
        base_effect_hit_rate: f64,
        base_break_effect: f64,
        base_err: f64,
        base_dmg_boost: f64,
        base_elem_dmg_boost: f64,
        base_elation: f64,
        toughness_dmg_reduction: f64,
        is_boss: bool,
        is_countdown: bool,
        is_battle_event: bool,
        is_unselectable: bool,
        is_memosprite: bool,
        is_stage_controller: bool,
        have_action_delay: bool,
        uses_special_sp: bool,
        master_name: Option<String>,
        damage_res: Option<HashMap<String, f64>>,
        reinit_zero_props: Option<Vec<String>>,
        custom_value_tag_hashes: Option<Vec<i32>>,
        damaging_control_skills: Option<Vec<String>>,
    ) -> PyResult<()> {
        let Some(e) = self.inner.world.get_entity_mut(name) else {
            return Err(PyKeyError::new_err(format!("Entity not found: {name}")));
        };
        e.avatar_id = avatar_id;
        e.monster_id = monster_id;
        e.monster_template_id = monster_template_id;
        e.monster_rank = monster_rank.to_string();
        e.monster_phase = monster_phase;
        e.max_phase = max_phase;
        e.avatar_base_type = avatar_base_type.to_string();
        e.base_def = base_def;
        e.base_white_hp = base_white_hp;
        e.base_white_speed = base_white_speed;
        e.base_white_def = base_white_def;
        e.base_outgoing_healing = base_outgoing_healing;
        e.base_effect_res = base_effect_res;
        e.base_effect_hit_rate = base_effect_hit_rate;
        e.base_break_effect = base_break_effect;
        e.base_err = base_err;
        e.base_dmg_boost = base_dmg_boost;
        e.base_elem_dmg_boost = base_elem_dmg_boost;
        e.base_elation = base_elation;
        e.toughness_dmg_reduction = toughness_dmg_reduction;
        e.is_boss = is_boss;
        e.is_countdown = is_countdown;
        e.is_battle_event = is_battle_event;
        e.is_unselectable = is_unselectable;
        e.is_memosprite = is_memosprite;
        e.is_stage_controller = is_stage_controller;
        e.have_action_delay = have_action_delay;
        e.uses_special_sp = uses_special_sp;
        e.master_name = master_name;
        if let Some(dres) = damage_res {
            e.damage_res = dres.into_iter().collect();
        }
        if let Some(cvth) = custom_value_tag_hashes {
            e.custom_value_tag_hashes = cvth.into_iter().collect();
        }
        if let Some(dcs) = damaging_control_skills {
            e.damaging_control_skills = dcs.into_iter().collect();
        }
        if let Some(zp) = reinit_zero_props {
            self.inner
                .world
                .modifier_engine
                .set_reinit_zero_props(name, zp.into_iter().collect());
        }
        self.inner.world.sync_views();
        Ok(())
    }

    fn set_entity_dynamics(&mut self, entity_name: &str, dynamics: HashMap<i32, f64>) {
        for (k, v) in dynamics {
            self.inner
                .world
                .entity_dynamics
                .insert((entity_name.to_string(), k), v);
        }
    }

    fn set_equip_dynamics(
        &mut self,
        entity_name: &str,
        ability_name: &str,
        dynamics: HashMap<i32, f64>,
    ) {
        for (k, v) in dynamics {
            self.inner.world.equip_dynamics.insert(
                (entity_name.to_string(), ability_name.to_string(), k),
                v,
            );
        }
    }

    fn set_control_skill_mapping(
        &mut self,
        entity_name: &str,
        control_key: &str,
        target_skill: &str,
    ) {
        self.inner.world.control_skill_mapping.insert(
            (entity_name.to_string(), control_key.to_string()),
            target_skill.to_string(),
        );
    }

    fn set_skill_abilities_by_key(
        &mut self,
        entity_name: &str,
        mapping: HashMap<String, String>,
    ) {
        if let Some(ss) = self.inner.skill_sets.get_mut(entity_name) {
            for (k, v) in mapping {
                ss.skill_abilities_by_key.insert(k, v);
            }
        }
    }

    fn set_skill_sp_bases(
        &mut self,
        entity_name: &str,
        mapping: HashMap<String, f64>,
    ) {
        if let Some(ss) = self.inner.skill_sets.get_mut(entity_name) {
            for (k, v) in mapping {
                ss.skill_sp_bases.insert(k, v);
            }
        }
    }

    fn set_skill_target_infos(
        &mut self,
        entity_name: &str,
        mapping: HashMap<String, String>,
    ) -> PyResult<()> {
        if let Some(ss) = self.inner.skill_sets.get_mut(entity_name) {
            for (k, v) in mapping {
                let parsed: serde_json::Value = serde_json::from_str(&v)
                    .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
                ss.skill_target_infos.insert(k, parsed);
            }
        }
        Ok(())
    }

    fn set_elation_skills(
        &mut self,
        entity_name: &str,
        skills: Vec<(String, String, i32, f64, String, i32, String, bool)>,
    ) {
        let specs: Vec<ElationSkillSpec> = skills
            .into_iter()
            .map(
                |(sk_name, entry_ability, skill_id, sp_base, attack_type, priority, target_type, has_static_8_1)| {
                    ElationSkillSpec {
                        sk_name,
                        entry_ability,
                        skill_id,
                        sp_base,
                        attack_type,
                        priority,
                        target_type,
                        has_static_8_1,
                    }
                },
            )
            .collect();
        self.inner
            .world
            .entity_elation_skills
            .insert(entity_name.to_string(), specs);
    }

    fn set_skill_list(&mut self, entity_name: &str, skill_list: Vec<(String, String)>) {
        self.inner
            .world
            .entity_skill_lists
            .insert(entity_name.to_string(), skill_list);
    }

    /// 导出单位各技能行的属性表（SkillTriggerKey -> {属性名: 数值}），
    /// 供 `RPG.GameCore.SetDynamicValueBySkillProperty` 读取 BPNeed/SPNeed 等。
    fn set_skill_props(&mut self, entity_name: &str, props: HashMap<String, HashMap<String, f64>>) {
        for (sk_key, row) in props {
            self.inner.world.entity_skill_props.insert(
                (entity_name.to_string(), sk_key),
                row.into_iter().collect(),
            );
        }
    }

    fn set_skill_tags(&mut self, entity_name: &str, skill_tags: HashMap<String, Vec<(i32, i32)>>) {
        if let Some(ent) = self.inner.world.get_entity_mut(entity_name) {
            for (sk_k, tags) in skill_tags {
                let entry = ent.skill_tags.entry(sk_k).or_default();
                for tg in tags {
                    if !entry.contains(&tg) {
                        entry.push(tg);
                    }
                }
            }
        }
    }

    fn set_record_sp_history(&mut self, enabled: bool) {
        self.inner.world.sp.record_history = enabled;
    }

    fn seed_property_watches(&mut self) {
        self.inner.world.seed_property_watches();
    }

    fn set_hp_shared_groups(&mut self, groups: HashMap<String, String>) {
        self.inner.world.hp_shared_groups.clear();
        for (sub_id, main_id) in groups {
            self.inner.world.hp_shared_groups.insert(sub_id, main_id);
        }
    }

    fn set_named_targets(&mut self, named_targets: HashMap<String, Vec<String>>) {
        for (k, v) in named_targets {
            self.inner.world.named_targets_map.insert(k, v);
        }
    }

    fn set_skill_property_overrides(
        &mut self,
        overrides: HashMap<String, Vec<(String, String, String, f64, bool)>>,
    ) {
        for (owner, items) in overrides {
            let list = self
                .inner
                .world
                .skill_property_overrides
                .entry(owner)
                .or_default();
            for (skill_name, property_type, operator_type, value, persistent) in items {
                list.push(SkillPropertyOverride {
                    skill_name,
                    property_type,
                    operator_type,
                    value,
                    persistent,
                });
            }
        }
    }

    fn set_modifier_status_tables(
        &mut self,
        status_types: HashMap<String, String>,
        can_dispel: HashMap<String, bool>,
    ) {
        let bundle = self.inner.world.bundle_mut();
        for (k, v) in status_types {
            bundle.modifier_status_types.insert(k, v);
        }
        for (k, v) in can_dispel {
            bundle.modifier_can_dispel.insert(k, v);
        }
    }

    fn set_rank_activated(&mut self, entity_name: &str, trigger_hashes: Vec<i32>) {
        for h in trigger_hashes {
            self.inner
                .world
                .rank_activated
                .insert((entity_name.to_string(), h));
        }
    }

    #[pyo3(signature = (stage_type="", elation_points=0.0, invasion_params=vec![]))]
    fn set_stage_meta(&mut self, stage_type: &str, elation_points: f64, invasion_params: Vec<f64>) {
        self.inner.world.stage_type = stage_type.to_string();
        self.inner.world.elation_points = elation_points;
        self.inner.world.invasion_monster_params = invasion_params;
    }

    #[pyo3(signature = (monster_rules=None, spawn_counts=None, decided=None))]
    fn set_invasion_state(
        &mut self,
        monster_rules: Option<HashMap<i32, Vec<bool>>>,
        spawn_counts: Option<HashMap<i32, usize>>,
        decided: Option<HashMap<String, bool>>,
    ) {
        if let Some(rules) = monster_rules {
            self.inner.world.invasion_monster_rules = rules.into_iter().collect();
        }
        if let Some(counts) = spawn_counts {
            *self.inner.world.invasion_spawn_counts.lock().unwrap() = counts.into_iter().collect();
        }
        if let Some(dec) = decided {
            *self.inner.world.invasion_target_cache.lock().unwrap() = dec.into_iter().collect();
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        monster_id,
        monster_template_id,
        name,
        rank="",
        level=80,
        max_hp=10000.0,
        base_atk=500.0,
        base_def=500.0,
        base_speed=100.0,
        max_toughness=30.0,
        initial_distance=10000.0,
        initial_delay_ratio=1.0,
        is_boss=false,
        weaknesses=vec![],
        damage_res=None,
        effect_res=0.10,
        ability_list=vec![],
        passive_start_abilities=vec![],
        initial_dynamics=None,
        custom_value_tag_hashes=None,
        ai_json=None,
    ))]
    fn register_summon_blueprint(
        &mut self,
        monster_id: i32,
        monster_template_id: i32,
        name: String,
        rank: &str,
        level: i32,
        max_hp: f64,
        base_atk: f64,
        base_def: f64,
        base_speed: f64,
        max_toughness: f64,
        initial_distance: f64,
        initial_delay_ratio: f64,
        is_boss: bool,
        weaknesses: Vec<String>,
        damage_res: Option<HashMap<String, f64>>,
        effect_res: f64,
        ability_list: Vec<String>,
        passive_start_abilities: Vec<String>,
        initial_dynamics: Option<HashMap<i32, f64>>,
        custom_value_tag_hashes: Option<Vec<i32>>,
        ai_json: Option<String>,
    ) {
        self.inner.world.summon_blueprints.insert(
            monster_id,
            SummonMonsterBlueprint {
                monster_id,
                monster_template_id,
                name,
                rank: rank.to_string(),
                level,
                max_hp,
                base_atk,
                base_def,
                base_speed,
                max_toughness,
                initial_distance,
                initial_delay_ratio,
                is_boss,
                weaknesses,
                damage_res: damage_res.unwrap_or_default().into_iter().collect(),
                effect_res,
                ability_list,
                passive_start_abilities,
                initial_dynamics: initial_dynamics.unwrap_or_default().into_iter().collect(),
                custom_value_tag_hashes: custom_value_tag_hashes
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                ai_spec_json: ai_json,
            },
        );
    }

    #[pyo3(signature = (is_infinite, cursor, max_count, max_field=5))]
    fn configure_infinite_wave(
        &mut self,
        is_infinite: bool,
        cursor: usize,
        max_count: usize,
        max_field: usize,
    ) {
        self.inner.world.is_infinite_wave = is_infinite;
        self.inner.world.infinite_wave_cursor = cursor;
        self.inner.world.infinite_wave_max_count = max_count;
        self.inner.world.infinite_wave_max_field = max_field.max(1);
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        monster_id,
        monster_template_id,
        elite_group,
        name,
        rank,
        level,
        max_hp,
        base_atk,
        base_def,
        base_speed,
        max_toughness,
        initial_distance,
        initial_delay_ratio,
        is_boss,
        weaknesses,
        damage_res=None,
        effect_res=0.0,
        ability_list=Vec::new(),
        passive_start_abilities=Vec::new(),
        initial_dynamics=None,
        custom_value_tag_hashes=None,
        ai_json=None
    ))]
    fn add_infinite_wave_enemy(
        &mut self,
        monster_id: i32,
        monster_template_id: i32,
        elite_group: i32,
        name: String,
        rank: &str,
        level: i32,
        max_hp: f64,
        base_atk: f64,
        base_def: f64,
        base_speed: f64,
        max_toughness: f64,
        initial_distance: f64,
        initial_delay_ratio: f64,
        is_boss: bool,
        weaknesses: Vec<String>,
        damage_res: Option<HashMap<String, f64>>,
        effect_res: f64,
        ability_list: Vec<String>,
        passive_start_abilities: Vec<String>,
        initial_dynamics: Option<HashMap<i32, f64>>,
        custom_value_tag_hashes: Option<Vec<i32>>,
        ai_json: Option<String>,
    ) {
        self.inner.world.infinite_wave_pool.push((
            SummonMonsterBlueprint {
                monster_id,
                monster_template_id,
                name,
                rank: rank.to_string(),
                level,
                max_hp,
                base_atk,
                base_def,
                base_speed,
                max_toughness,
                initial_distance,
                initial_delay_ratio,
                is_boss,
                weaknesses,
                damage_res: damage_res.unwrap_or_default().into_iter().collect(),
                effect_res,
                ability_list,
                passive_start_abilities,
                initial_dynamics: initial_dynamics.unwrap_or_default().into_iter().collect(),
                custom_value_tag_hashes: custom_value_tag_hashes
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                ai_spec_json: ai_json,
            },
            elite_group,
        ));
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        event_id,
        event_sub_type="",
        team="TeamNeutral",
        level=80,
        base_speed=100.0,
        base_atk=100.0,
        max_hp=1000.0,
        max_sp=0.0,
        element="",
        have_action_delay=true,
        ability_list=vec![],
        passive_start_abilities=vec![],
        initial_dynamics=None,
        skills=None,
        default_skill_key="Skill01",
        elation_skills=None,
        skill_list=None,
        skill_tags=None,
    ))]
    fn register_battle_event_blueprint(
        &mut self,
        event_id: i32,
        event_sub_type: &str,
        team: &str,
        level: i32,
        base_speed: f64,
        base_atk: f64,
        max_hp: f64,
        max_sp: f64,
        element: &str,
        have_action_delay: bool,
        ability_list: Vec<String>,
        passive_start_abilities: Vec<String>,
        initial_dynamics: Option<HashMap<i32, f64>>,
        skills: Option<HashMap<String, (i32, String, String, String, bool)>>,
        default_skill_key: &str,
        elation_skills: Option<Vec<(String, String, i32, f64, String, i32, String, bool)>>,
        skill_list: Option<Vec<(String, String)>>,
        skill_tags: Option<HashMap<String, Vec<(i32, i32)>>>,
    ) {
        let mut skill_map: FxHashMap<String, BattleEventSkillMeta> = FxHashMap::default();
        if let Some(sk) = skills {
            for (k, (sid, entry, stype, atype, always_auto)) in sk {
                skill_map.insert(
                    k,
                    BattleEventSkillMeta {
                        skill_id: sid,
                        entry_ability: entry,
                        skill_type: stype,
                        attack_type: atype,
                        always_auto_lock: always_auto,
                    },
                );
            }
        }
        let elation_specs: Vec<ElationSkillSpec> = elation_skills
            .unwrap_or_default()
            .into_iter()
            .map(
                |(sk_name, entry_ability, skill_id, sp_base, attack_type, priority, target_type, has_static_8_1)| {
                    ElationSkillSpec {
                        sk_name,
                        entry_ability,
                        skill_id,
                        sp_base,
                        attack_type,
                        priority,
                        target_type,
                        has_static_8_1,
                    }
                },
            )
            .collect();
        self.inner.world.battle_event_blueprints.insert(
            event_id,
            BattleEventBlueprint {
                event_id,
                event_sub_type: event_sub_type.to_string(),
                team: team.to_string(),
                level,
                base_speed,
                base_atk,
                max_hp,
                max_sp,
                element: element.to_string(),
                have_action_delay,
                ability_list,
                passive_start_abilities,
                initial_dynamics: initial_dynamics.unwrap_or_default().into_iter().collect(),
                skills: skill_map,
                skill_list: skill_list.unwrap_or_default(),
                skill_tags: skill_tags.unwrap_or_default().into_iter().collect(),
                elation_skills: elation_specs,
                default_skill_key: default_skill_key.to_string(),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        servant_id,
        name,
        hp_base=0.0,
        hp_inherit=0.5,
        speed_base=0.0,
        speed_inherit=1.0,
        ability_list=vec![],
        passive_start_abilities=vec![],
        initial_dynamics=None,
        basic_ability="",
        skill_ability="",
        skill_abilities_by_key=None,
        skill_sp_bases=None,
        is_player_controlled=false,
    ))]
    fn register_servant_blueprint(
        &mut self,
        servant_id: i32,
        name: String,
        hp_base: f64,
        hp_inherit: f64,
        speed_base: f64,
        speed_inherit: f64,
        ability_list: Vec<String>,
        passive_start_abilities: Vec<String>,
        initial_dynamics: Option<HashMap<i32, f64>>,
        basic_ability: &str,
        skill_ability: &str,
        skill_abilities_by_key: Option<HashMap<String, String>>,
        skill_sp_bases: Option<HashMap<String, f64>>,
        is_player_controlled: bool,
    ) {
        self.inner.world.servant_blueprints.insert(
            servant_id,
            ServantBlueprint {
                servant_id,
                name,
                hp_base,
                hp_inherit,
                speed_base,
                speed_inherit,
                ability_list,
                passive_start_abilities,
                initial_dynamics: initial_dynamics.unwrap_or_default().into_iter().collect(),
                basic_ability: basic_ability.to_string(),
                skill_ability: skill_ability.to_string(),
                skill_abilities_by_key: skill_abilities_by_key
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                skill_sp_bases: skill_sp_bases
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                is_player_controlled,
            },
        );
    }

    fn set_entity_player_controlled(&mut self, entity_name: &str, value: bool) {
        if let Some(ent) = self.inner.world.get_entity_mut(entity_name) {
            ent.is_player_controlled = value;
        }
    }

    fn set_enemy_ai_json(&mut self, entity_name: &str, ai_json: &str) -> PyResult<()> {
        self.inner
            .set_enemy_ai_json(entity_name, ai_json)
            .map_err(PyValueError::new_err)
    }

    /// 诊断用：导出待执行排队的规模与关键标记，用于定位 actor / AV 分歧。
    fn debug_pending(&self) -> Vec<(String, String)> {
        let w = &self.inner.world;
        vec![
            ("elation_points".to_string(), format!("{}", w.elation_points)),
            ("in_elation_time".to_string(), format!("{}", w.in_elation_time)),
            (
                "pending_elation_starts".to_string(),
                w.pending_elation_starts.len().to_string(),
            ),
            ("pending_inserts".to_string(), w.pending_inserts.len().to_string()),
            (
                "pending_insert_actions".to_string(),
                w.pending_insert_actions.len().to_string(),
            ),
            (
                "one_more".to_string(),
                w.pending_use_skill_one_more
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            (
                "immediate_jump".to_string(),
                w.pending_turn_immediate_jump.to_string(),
            ),
            (
                "ready_queue".to_string(),
                w.ready_queue.join(","),
            ),
        ]
    }

    fn entity_names(&self) -> Vec<String> {
        self.inner.world.entities.iter().map(|e| e.name.clone()).collect()
    }

    fn set_battle_started(&mut self, started: bool) {
        self.inner.battle_started = started;
    }

    fn set_auto_ult(&mut self, enabled: bool) {
        self.inner.auto_ult = enabled;
    }

    #[pyo3(signature = (ready, natural_due=vec![]))]
    fn sync_ready_queue(&mut self, ready: Vec<String>, natural_due: Vec<String>) {
        self.inner.sync_ready_queue(ready, natural_due);
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (actor_id, ability_name, target_ids=vec![], priority_key="Character_ChainSkill", dynamic_values=None, custom_strings=None, skill_type="FollowUp", attack_type="Insert", category="FollowUp"))]
    fn schedule_insert_ability(
        &mut self,
        actor_id: &str,
        ability_name: &str,
        target_ids: Vec<String>,
        priority_key: &str,
        dynamic_values: Option<&Bound<'_, PyDict>>,
        custom_strings: Option<&Bound<'_, PyDict>>,
        skill_type: &str,
        attack_type: &str,
        category: &str,
    ) -> PyResult<u64> {
        let mut dyn_map = FxHashMap::default();
        if let Some(d) = dynamic_values {
            for (k, v) in d.iter() {
                let val: f64 = v.extract()?;
                let key_hash: i32 = if let Ok(h) = k.extract::<i32>() {
                    h
                } else {
                    let ks: String = k.extract()?;
                    expr::dotnet_hash(&ks)
                };
                dyn_map.insert(key_hash, val);
            }
        }
        let mut str_map = FxHashMap::default();
        if let Some(s) = custom_strings {
            for (k, v) in s.iter() {
                str_map.insert(k.extract::<String>()?, v.extract::<String>()?);
            }
        }
        let cat = match category.to_ascii_uppercase().as_str() {
            "IMMEDIATE_EXTRA_TURN" | "IMMEDIATEEXTRATURN" => {
                ActionScheduleCategory::ImmediateExtraTurn
            }
            "ULTIMATE" => ActionScheduleCategory::Ultimate,
            "AUTO_SKILL" | "AUTOSKILL" => ActionScheduleCategory::AutoSkill,
            "ELATION_SKILL" | "ELATIONSKILL" => ActionScheduleCategory::ElationSkill,
            "RESERVED_EXTRA_TURN" | "RESERVEDEXTRATURN" => {
                ActionScheduleCategory::ReservedExtraTurn
            }
            "VOYAGE_EXTRA_TURN" | "VOYAGEEXTRATURN" => ActionScheduleCategory::VoyageExtraTurn,
            _ => ActionScheduleCategory::FollowUp,
        };
        Ok(self.inner.schedule_followup_ability_with_context(
            actor_id,
            ability_name,
            target_ids,
            cat,
            FollowUpPhase::Normal,
            Some(priority_key.to_string()),
            skill_type,
            attack_type,
            dyn_map,
            str_map,
        ))
    }

    #[pyo3(signature = (actor_id, name, action_kind="SKILL", category="AUTO_SKILL", target_ids=vec![]))]
    fn schedule_insert_action(
        &mut self,
        actor_id: &str,
        name: &str,
        action_kind: &str,
        category: &str,
        target_ids: Vec<String>,
    ) {
        let kind = match action_kind.to_ascii_uppercase().as_str() {
            "BASIC" | "NORMAL" => ActionKind::Basic,
            "ULTIMATE" | "ULTRA" => ActionKind::Ultimate,
            "FOLLOW_UP" | "FOLLOWUP" => ActionKind::FollowUp,
            "TALENT" => ActionKind::Talent,
            _ => ActionKind::Skill,
        };
        let cat = match category.to_ascii_uppercase().as_str() {
            "IMMEDIATE_EXTRA_TURN" | "IMMEDIATEEXTRATURN" => {
                ActionScheduleCategory::ImmediateExtraTurn
            }
            "ULTIMATE" => ActionScheduleCategory::Ultimate,
            "FOLLOW_UP" | "FOLLOWUP" => ActionScheduleCategory::FollowUp,
            "ELATION_SKILL" | "ELATIONSKILL" => ActionScheduleCategory::ElationSkill,
            "RESERVED_EXTRA_TURN" | "RESERVEDEXTRATURN" => {
                ActionScheduleCategory::ReservedExtraTurn
            }
            "VOYAGE_EXTRA_TURN" | "VOYAGEEXTRATURN" => ActionScheduleCategory::VoyageExtraTurn,
            _ => ActionScheduleCategory::AutoSkill,
        };
        self.inner
            .world
            .pending_insert_actions
            .push(PendingInsertAction {
                actor_id: actor_id.to_string(),
                name: name.to_string(),
                action_kind: kind,
                category: cat,
                target_ids,
                custom_tags: Vec::new(),
                active_predicate: None,
                on_insert_abort: None,
                pred_ctx: ExecutionContext::new(actor_id, ""),
                abort_on_wave_clear: false,
                emit_insert_events: false,
            });
        self.inner.flush_pending_inserts();
    }

    fn drain_scheduler(&mut self) -> PyResult<usize> {
        self.inner
            .drain_scheduler()
            .map_err(PyValueError::new_err)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        uid,
        spawn_order,
        name,
        caster_id,
        owner_id,
        ability_name="",
        layer=1,
        max_layer=1,
        life_time=None,
        life_step_moment="TurnEnd",
        stacking="ReplaceByCaster",
        status_type="",
        behavior_flags=vec![],
        dynamic_values=None,
        properties=None,
        convert_properties=None,
        custom_strings=None,
        sub_modifier_links=vec![],
        is_halo=false,
        halo_parent_uid=None,
        shield_value=0.0,
        shield_max=0.0,
    ))]
    fn restore_modifier_instance(
        &mut self,
        uid: u64,
        spawn_order: u64,
        name: String,
        caster_id: String,
        owner_id: String,
        ability_name: &str,
        layer: i32,
        max_layer: i32,
        life_time: Option<f64>,
        life_step_moment: &str,
        stacking: &str,
        status_type: &str,
        behavior_flags: Vec<String>,
        dynamic_values: Option<HashMap<i32, f64>>,
        properties: Option<HashMap<String, f64>>,
        convert_properties: Option<HashMap<String, f64>>,
        custom_strings: Option<HashMap<String, String>>,
        sub_modifier_links: Vec<(String, String, u64)>,
        is_halo: bool,
        halo_parent_uid: Option<u64>,
        shield_value: f64,
        shield_max: f64,
    ) -> u64 {
        let inst = VmModifierInstance {
            uid,
            spawn_order,
            name,
            caster_id,
            owner_id,
            ability_name: ability_name.to_string(),
            layer,
            max_layer,
            life_time,
            life_step_moment: life_step_moment.to_string(),
            stacking: StackingType::from_str_name(stacking),
            status_type: status_type.to_string(),
            behavior_flags: behavior_flags.into_iter().collect::<FxHashSet<_>>(),
            dynamic_values: dynamic_values.unwrap_or_default().into_iter().collect(),
            properties: properties.unwrap_or_default().into_iter().collect(),
            convert_properties: convert_properties.unwrap_or_default().into_iter().collect(),
            custom_strings: custom_strings.unwrap_or_default().into_iter().collect(),
            value_binds: Vec::new(),
            dependency_on_remove: None,
            sub_modifier_links,
            is_halo,
            halo_parent_uid,
            range_states: FxHashMap::default(),
            shield_value,
            shield_max,
            team_block_rate: 1.0,
            team_block_max: 0.0,
            team_block_cur: 0.0,
            team_block_predicate: None,
            attached_departed: false,
            attached_departed_targets: FxHashSet::default(),
            attached_unselectable: false,
            attached_unselectable_targets: FxHashSet::default(),
            attached_unselectable_team_entries: Vec::new(),
            enabled_negative_hp: false,
            enabled_negative_hp_targets: FxHashSet::default(),
            applied_lock_action_delay: false,
            stacked_weaknesses: FxHashMap::default(),
            weak_resistance_deltas: FxHashMap::default(),
            stacked_status_resistance: FxHashMap::default(),
            disabled_skill_types: FxHashSet::default(),
            stacked_red_stance: (0.0, 0),
            destroyed: false,
            stats_detached: false,
        };
        let bundle = self.inner.world.bundle.clone();
        self.inner
            .world
            .modifier_engine
            .restore_modifier_instance(&bundle, inst)
    }

    #[pyo3(signature = (name, current_hp, energy, current_toughness, is_broken=false, distance_remaining=10000.0, shield=0.0, locked_hp_thresholds=None))]
    fn set_entity_runtime_state(
        &mut self,
        name: &str,
        current_hp: f64,
        energy: f64,
        current_toughness: f64,
        is_broken: bool,
        distance_remaining: f64,
        shield: f64,
        locked_hp_thresholds: Option<HashMap<String, f64>>,
    ) -> PyResult<()> {
        let Some(e) = self.inner.world.get_entity_mut(name) else {
            return Err(PyKeyError::new_err(format!("Entity not found: {name}")));
        };
        e.current_hp = current_hp;
        e.energy = energy;
        e.current_toughness = current_toughness;
        e.is_broken = is_broken;
        e.distance_remaining = distance_remaining;
        e.shield = shield;
        if let Some(locks) = locked_hp_thresholds {
            e.locked_hp_thresholds = locks.into_iter().collect();
        }
        self.inner.world.sync_views();
        Ok(())
    }

    #[pyo3(signature = (owner_id=None))]
    fn modifier_count(&self, owner_id: Option<&str>) -> usize {
        self.inner.world.modifier_engine.active_count(owner_id)
    }

    #[pyo3(signature = (use_techniques=false))]
    fn start_battle(&mut self, use_techniques: bool) -> PyResult<()> {
        self.inner
            .start_battle(use_techniques)
            .map_err(PyValueError::new_err)
    }

    #[pyo3(signature = (ability_name, caster_id, ability_targets=vec![], skill_type="Skill", attack_type="Skill", phase="OnStart"))]
    fn execute_ability(
        &mut self,
        ability_name: &str,
        caster_id: &str,
        ability_targets: Vec<String>,
        skill_type: &str,
        attack_type: &str,
        phase: &str,
    ) -> PyResult<()> {
        let mut ctx = ExecutionContext::new(caster_id, ability_name);
        ctx.skill_target_ids = ability_targets.clone();
        ctx.ability_target_ids = ability_targets;
        ctx.current_skill_type = skill_type.to_string();
        ctx.current_attack_type = attack_type.to_string();
        self.inner
            .world
            .execute_ability(ability_name, ctx, phase)
            .map_err(PyValueError::new_err)?;
        self.inner
            .drain_scheduler()
            .map_err(PyValueError::new_err)?;
        Ok(())
    }

    #[pyo3(signature = (action_override=None, target_ids=None))]
    fn step(
        &mut self,
        action_override: Option<&str>,
        target_ids: Option<Vec<String>>,
    ) -> PyResult<Option<String>> {
        let act = match action_override {
            Some("Basic") | Some("Normal") | Some("A") => Some(ActionKind::Basic),
            Some("Skill") | Some("BPSkill") | Some("E") => Some(ActionKind::Skill),
            _ => None,
        };
        self.inner
            .step(act, target_ids)
            .map_err(PyValueError::new_err)
    }

    #[pyo3(signature = (actor_name, target_ids=None))]
    fn cast_ultimate(
        &mut self,
        actor_name: &str,
        target_ids: Option<Vec<String>>,
    ) -> PyResult<bool> {
        self.inner
            .cast_ultimate(actor_name, target_ids)
            .map_err(PyValueError::new_err)
    }

    fn entity_stat(&mut self, name: &str, stat_type: &str) -> PyResult<f64> {
        let st = StatType::from_str_name(stat_type)
            .ok_or_else(|| PyValueError::new_err(format!("unknown StatType: {stat_type}")))?;
        Ok(self
            .inner
            .world
            .calculate_entity_stat(name, st, false, None))
    }

    fn entity_state(&self, name: &str) -> Option<(f64, f64, f64, f64, bool)> {
        self.inner.world.get_entity(name).map(|e| {
            (
                e.current_hp,
                e.energy,
                e.current_toughness,
                e.distance_remaining,
                e.is_broken,
            )
        })
    }

    fn has_modifier(&self, owner: &str, name: &str) -> bool {
        self.inner
            .world
            .modifier_engine
            .has_modifier(owner, name, None)
    }

    fn entity_dynamic(&self, owner: &str, key: &str) -> Option<f64> {
        let kh = expr::dotnet_hash(key);
        self.inner
            .world
            .entity_dynamics
            .get(&(owner.to_string(), kh))
            .copied()
    }

    fn entity_modifiers(&self, owner: &str) -> Vec<String> {
        self.inner
            .world
            .modifier_engine
            .get_owner_modifier_uids(owner, None)
            .into_iter()
            .filter_map(|uid| {
                self.inner
                    .world
                    .modifier_engine
                    .get_modifier(uid)
                    .map(|m| m.name.clone())
            })
            .collect()
    }

    fn damage_log_records(&self) -> Vec<(String, String, String, String, String, f64, f64, bool)> {
        self.inner
            .world
            .damage_log
            .iter()
            .map(|r| {
                (
                    r.attacker_id.clone(),
                    r.target_id.clone(),
                    r.ability_name.clone(),
                    r.element.clone(),
                    r.skill_type.clone(),
                    r.breakdown.final_damage,
                    r.toughness_damage,
                    r.breakdown.is_crit,
                )
            })
            .collect()
    }

    fn damage_log_breakdowns(&self) -> Vec<(String, String, String, PyDamageBreakdown)> {
        self.inner
            .world
            .damage_log
            .iter()
            .map(|r| {
                (
                    r.attacker_id.clone(),
                    r.target_id.clone(),
                    r.ability_name.clone(),
                    PyDamageBreakdown {
                        inner: r.breakdown.clone(),
                    },
                )
            })
            .collect()
    }

    #[getter]
    fn current_sp(&self) -> i32 {
        self.inner.world.sp.current_sp
    }

    #[getter]
    fn current_av(&self) -> f64 {
        self.inner.world.current_av
    }

    #[getter]
    fn task_count(&self) -> u64 {
        self.inner.world.task_count
    }

    #[getter]
    fn total_damage(&self) -> f64 {
        self.inner
            .world
            .damage_log
            .iter()
            .map(|r| r.breakdown.final_damage)
            .sum()
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        name,
        base_speed=100.0,
        max_hp=3000.0,
        is_enemy=false,
        base_atk=1000.0,
        base_white_atk=0.0,
        base_crit_rate=0.05,
        base_crit_dmg=0.50,
        level=80,
        element="",
        weaknesses=vec![],
        max_toughness=0.0,
        max_energy=120.0,
        initial_energy=0.0,
        policy="E",
        basic_ability="",
        skill_ability="",
        ult_ability="",
        talent_ability="",
        enemy_skills=vec![],
        basic_sp_delta=1,
        skill_sp_delta=-1,
    ))]
    fn add_entity(
        &mut self,
        name: String,
        base_speed: f64,
        max_hp: f64,
        is_enemy: bool,
        base_atk: f64,
        base_white_atk: f64,
        base_crit_rate: f64,
        base_crit_dmg: f64,
        level: i32,
        element: &str,
        weaknesses: Vec<String>,
        max_toughness: f64,
        max_energy: f64,
        initial_energy: f64,
        policy: &str,
        basic_ability: &str,
        skill_ability: &str,
        ult_ability: &str,
        talent_ability: &str,
        enemy_skills: Vec<String>,
        basic_sp_delta: i32,
        skill_sp_delta: i32,
    ) {
        let eid = EntityId(self.next_eid);
        self.next_eid += 1;
        let mut e = Entity::new(eid, name, base_speed, max_hp, is_enemy);
        e.base_atk = base_atk;
        e.base_white_atk = base_white_atk;
        e.base_crit_rate = base_crit_rate;
        e.base_crit_dmg = base_crit_dmg;
        e.level = level;
        e.element = element.to_string();
        e.weaknesses = weaknesses;
        e.max_toughness = max_toughness;
        e.current_toughness = max_toughness;
        e.max_energy = max_energy;
        e.energy = initial_energy;
        e.policy = policy.to_string();
        let mut ss = if is_enemy {
            ActorSkillSet::enemy(enemy_skills)
        } else {
            let mut s = ActorSkillSet::ally(basic_ability, skill_ability, ult_ability);
            s.basic_sp_delta = basic_sp_delta;
            s.skill_sp_delta = skill_sp_delta;
            s
        };
        ss.talent_ability = talent_ability.to_string();
        self.inner.add_entity(e, ss);
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        wave_index,
        enemy_name,
        base_speed=100.0,
        max_hp=100000.0,
        level=90,
        weaknesses=vec![],
        max_toughness=120.0,
        enemy_skills=vec![],
    ))]
    fn add_wave_enemy(
        &mut self,
        wave_index: i32,
        enemy_name: String,
        base_speed: f64,
        max_hp: f64,
        level: i32,
        weaknesses: Vec<String>,
        max_toughness: f64,
        enemy_skills: Vec<String>,
    ) {
        let eid = EntityId(self.next_eid);
        self.next_eid += 1;
        let mut e = Entity::new(eid, enemy_name, base_speed, max_hp, true);
        e.level = level;
        e.weaknesses = weaknesses;
        e.max_toughness = max_toughness;
        e.current_toughness = max_toughness;
        self.inner.add_wave(WaveSpec {
            wave_index,
            enemies: vec![(e, ActorSkillSet::enemy(enemy_skills))],
        });
    }

    fn clone_sim(&self) -> Self {
        self.clone()
    }

    #[pyo3(signature = (max_av=150.0, max_turns=100))]
    fn run_until_av(&mut self, max_av: f64, max_turns: usize) -> PyResult<HashMap<String, f64>> {
        let s = self
            .inner
            .run_until_av(max_av, max_turns)
            .map_err(PyValueError::new_err)?;
        let mut out = HashMap::new();
        out.insert("total_turns".to_string(), s.total_turns as f64);
        out.insert("total_actions".to_string(), s.total_actions as f64);
        out.insert("final_av".to_string(), s.final_av);
        out.insert("final_cycle".to_string(), s.final_cycle as f64);
        out.insert("final_wave".to_string(), s.final_wave as f64);
        out.insert("total_damage".to_string(), s.total_damage);
        out.insert("total_hits".to_string(), s.total_hits as f64);
        out.insert("victory".to_string(), if s.victory { 1.0 } else { 0.0 });
        Ok(out)
    }

    /// Benchmark helper: clone and run N complete battles in pure Rust without GIL overhead.
    #[pyo3(signature = (max_av=250.0, max_turns=50, rollouts=100))]
    fn bench_rollouts(&self, max_av: f64, max_turns: usize, rollouts: usize) -> PyResult<f64> {
        let mut total = 0.0;
        for _ in 0..rollouts {
            let mut sim = self.inner.clone();
            let s = sim
                .run_until_av(max_av, max_turns)
                .map_err(PyValueError::new_err)?;
            total += s.total_damage;
        }
        Ok(total / rollouts.max(1) as f64)
    }

    fn set_strict_unknown_tasks(&mut self, strict: bool) {
        self.inner.world.strict_unknown_tasks = strict;
    }

    fn unhandled_task_counts(&self) -> HashMap<String, usize> {
        self.inner
            .world
            .unhandled_task_counts
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect()
    }

    fn clear_unhandled_task_counts(&mut self) {
        self.inner.world.unhandled_task_counts.clear();
    }

    fn turn_log_actions(&self) -> Vec<(i64, i32, f64, String, String, f64)> {
        self.inner
            .turn_log
            .iter()
            .map(|r| {
                (
                    r.turn_id,
                    r.wave,
                    r.av,
                    r.actor_name.clone(),
                    r.action_kind.clone(),
                    r.damage_dealt,
                )
            })
            .collect()
    }

    fn sp_history(&self) -> Vec<(f64, String, i32, String, i32, i32)> {
        self.inner
            .world
            .sp
            .history
            .iter()
            .map(|r| {
                (
                    r.av,
                    r.actor.clone(),
                    r.change,
                    r.action.clone(),
                    r.current,
                    r.max_sp,
                )
            })
            .collect()
    }
}

#[pymodule]
fn hsr_kernel(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(dotnet_hash, m)?)?;
    m.add_function(wrap_pyfunction!(eval_compiled_expr, m)?)?;
    m.add_function(wrap_pyfunction!(bench_eval_expr, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_priority_rank, m)?)?;
    m.add_function(wrap_pyfunction!(is_deathrattle_priority_key, m)?)?;
    m.add_function(wrap_pyfunction!(is_summon_priority_key, m)?)?;
    m.add_function(wrap_pyfunction!(calculate_damage, m)?)?;
    m.add_class::<PyCompiledPostfixExpr>()?;
    m.add_class::<PySkillPointManager>()?;
    m.add_class::<PyDamageBreakdown>()?;
    m.add_class::<PyStatusManager>()?;
    m.add_class::<PyActionScheduler>()?;
    m.add_class::<PyCompiledAbilityBundle>()?;
    m.add_class::<PyModifierEngine>()?;
    m.add_class::<PyBattleWorld>()?;
    m.add_class::<PyTurnSimulator>()?;
    Ok(())
}
