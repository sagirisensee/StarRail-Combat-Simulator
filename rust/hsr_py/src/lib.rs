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
    AvatarChangeBlueprint, BattleEventBlueprint, BattleEventSkillMeta, BattleWorld,
    ElationSkillSpec, PendingInsertAction, ServantBlueprint, SkillPropertyOverride,
    SummonMonsterBlueprint,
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
            .collect_event_callbacks(&bundle.inner, event_name, owner_id, None, None, None, None, None, None)
            .into_iter()
            .map(|c| (c.priority, c.mod_uid, c.mod_name, c.ability_name))
            .collect()
    }
}

#[pyclass(name = "BattleWorld", unsendable)]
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

#[pyclass(name = "TurnSimulator", unsendable)]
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

    fn export_kernel_snapshot_json(&mut self) -> String {
        self.inner.export_kernel_snapshot_json()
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
        elation_echo_point_max=None,
        phase_max_hps=None,
        phase_max_toughnesses=None,
        stance_count=1,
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
        elation_echo_point_max: Option<f64>,
        phase_max_hps: Option<Vec<f64>>,
        phase_max_toughnesses: Option<Vec<f64>>,
        stance_count: i32,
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
        if let Some(max_echo) = elation_echo_point_max {
            e.elation_echo_point_max = Some(max_echo);
        }
        if let Some(ph_hps) = phase_max_hps {
            if ph_hps.len() as i32 > e.max_phase {
                e.max_phase = ph_hps.len() as i32;
            }
            e.phase_max_hps = ph_hps;
        }
        if let Some(ph_t) = phase_max_toughnesses {
            e.phase_max_toughnesses = ph_t;
        }
        let sc = stance_count.max(1);
        e.max_stance_count = sc;
        e.current_stance_count = sc;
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

    fn set_skill_sp_needs(
        &mut self,
        entity_name: &str,
        mapping: HashMap<String, f64>,
    ) {
        if let Some(ss) = self.inner.skill_sets.get_mut(entity_name) {
            for (k, v) in mapping {
                ss.skill_sp_needs.insert(k, v);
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

    /// 登记“连续行动锁定”技能键（Python `_hold_turn_skills`：SkillList 条目含 FakeSkillConfig）。
    fn set_hold_turn_skills(&mut self, entity_name: &str, skill_keys: Vec<String>) {
        self.inner
            .world
            .entity_hold_turn_skills
            .insert(entity_name.to_string(), skill_keys.into_iter().collect());
    }

    /// 登记全局附加角色 ID（Python `rt.appended_global_avatar_ids`）。
    fn set_appended_global_avatar_ids(&mut self, ids: Vec<u32>) {
        self.inner.world.appended_global_avatar_ids = ids.into_iter().collect();
    }

    /// 登记全局附加角色的基础属性表（aid -> {prop: val}）。
    fn set_appended_global_avatar_props(&mut self, props: HashMap<u32, HashMap<String, f64>>) {
        self.inner.world.appended_global_avatar_props = props
            .into_iter()
            .map(|(aid, m)| (aid, m.into_iter().collect()))
            .collect();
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

    fn set_record_break_damage(&mut self, enabled: bool) {
        self.inner.world.record_break_damage = enabled;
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

    fn set_entity_boost_points(&mut self, boost_points: HashMap<String, f64>) {
        self.inner.world.entity_boost_points.clear();
        for (k, v) in boost_points {
            self.inner.world.entity_boost_points.insert(k, v);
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

    fn set_non_negative_dynamics(&mut self, entity_name: &str, hashes: Vec<i32>) {
        for h in hashes {
            self.inner
                .world
                .non_negative_dynamics
                .insert((entity_name.to_string(), h));
        }
    }

    #[pyo3(signature = (stage_type="", elation_points=0.0, invasion_params=vec![], stage_id=0))]
    fn set_stage_meta(&mut self, stage_type: &str, elation_points: f64, invasion_params: Vec<f64>, stage_id: i32) {
        self.inner.world.stage_type = stage_type.to_string();
        self.inner.world.elation_points = elation_points;
        self.inner.world.invasion_monster_params = invasion_params;
        self.inner.world.stage_id = stage_id;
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
            *self.inner.world.invasion_spawn_counts.borrow_mut() = counts.into_iter().collect();
        }
        if let Some(dec) = decided {
            *self.inner.world.invasion_target_cache.borrow_mut() = dec.into_iter().collect();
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
        max_phase=1,
        phase_max_hps=None,
        phase_max_toughnesses=None,
        stance_count=1,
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
        max_phase: i32,
        phase_max_hps: Option<Vec<f64>>,
        phase_max_toughnesses: Option<Vec<f64>>,
        stance_count: i32,
    ) {
        let ph_hps = phase_max_hps.unwrap_or_default();
        let eff_max_phase = max_phase.max(ph_hps.len() as i32).max(1);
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
                max_phase: eff_max_phase,
                phase_max_hps: ph_hps,
                phase_max_toughnesses: phase_max_toughnesses.unwrap_or_default(),
                stance_count: stance_count.max(1),
                summon_ids: Vec::new(),
            },
        );
    }

    #[pyo3(signature = (is_infinite, cursor, max_count, max_field=5, recorded_formation_slots=None))]
    fn configure_infinite_wave(
        &mut self,
        is_infinite: bool,
        cursor: usize,
        max_count: usize,
        max_field: usize,
        recorded_formation_slots: Option<Vec<i32>>,
    ) {
        self.inner.world.is_infinite_wave = is_infinite;
        self.inner.world.infinite_wave_cursor = cursor;
        self.inner.world.infinite_wave_max_count = max_count;
        self.inner.world.infinite_wave_max_field = max_field.max(1);
        if is_infinite {
            let mut formation_count = 0usize;
            for e in &mut self.inner.world.entities {
                if !e.is_enemy
                    || e.is_stage_controller
                    || e.is_battle_event
                    || e.is_countdown
                    || e.not_in_formation
                {
                    continue;
                }
                if e.infinite_formation_slot.is_none() {
                    e.infinite_formation_slot = Some(formation_count);
                }
                formation_count += 1;
            }
        }
        if let Some(slots) = recorded_formation_slots {
            self.inner.world.recorded_formation_slots = slots;
        }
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
        ai_json=None,
        max_phase=1,
        phase_max_hps=None,
        phase_max_toughnesses=None,
        stance_count=1,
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
        max_phase: i32,
        phase_max_hps: Option<Vec<f64>>,
        phase_max_toughnesses: Option<Vec<f64>>,
        stance_count: i32,
    ) {
        let ph_hps = phase_max_hps.unwrap_or_default();
        let eff_max_phase = max_phase.max(ph_hps.len() as i32).max(1);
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
                max_phase: eff_max_phase,
                phase_max_hps: ph_hps,
                phase_max_toughnesses: phase_max_toughnesses.unwrap_or_default(),
                stance_count: stance_count.max(1),
                summon_ids: Vec::new(),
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
        skill_ids_by_key=None,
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
        skill_ids_by_key: Option<HashMap<String, i32>>,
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
                skill_ids_by_key: skill_ids_by_key
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                skill_target_infos: Default::default(),
                is_player_controlled,
            },
        );
    }

    fn set_servant_skill_target_infos(
        &mut self,
        servant_id: i32,
        target_infos_json: HashMap<String, String>,
    ) {
        if let Some(bp) = self.inner.world.servant_blueprints.get_mut(&servant_id) {
            for (k, v_json) in target_infos_json {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&v_json) {
                    bp.skill_target_infos.insert(k, val);
                }
            }
        }
    }

    #[pyo3(signature = (
        avatar_id,
        skill01_ability="",
        skill01_sp_cost=0,
        skill01_id=0,
        passive_ability="",
        initial_dynamics=None,
    ))]
    fn register_avatar_change_blueprint(
        &mut self,
        avatar_id: i32,
        skill01_ability: &str,
        skill01_sp_cost: i32,
        skill01_id: i32,
        passive_ability: &str,
        initial_dynamics: Option<HashMap<i32, f64>>,
    ) {
        self.inner.world.avatar_change_blueprints.insert(
            avatar_id,
            AvatarChangeBlueprint {
                avatar_id,
                skill01_ability: skill01_ability.to_string(),
                skill01_sp_cost,
                skill01_id,
                passive_ability: passive_ability.to_string(),
                initial_dynamics: initial_dynamics.unwrap_or_default().into_iter().collect(),
                skill_param_bindings: Vec::new(),
            },
        );
    }

    fn set_entity_player_controlled(&mut self, entity_name: &str, value: bool) {
        if let Some(ent) = self.inner.world.get_entity_mut(entity_name) {
            ent.is_player_controlled = value;
        }
    }

    fn set_entity_spawn_seq(&mut self, entity_name: &str, spawn_seq: usize) {
        self.inner.set_entity_spawn_seq(entity_name, spawn_seq);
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
                "staging_intents".to_string(),
                w.scheduler.staging_intents.len().to_string(),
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
            (
                "current_skill_name".to_string(),
                w.current_skill_name.clone(),
            ),
            (
                "elation_time_units".to_string(),
                w.elation_time_units.join(","),
            ),
            (
                "elation_time_override_points".to_string(),
                format!("{}", w.elation_time_override_points),
            ),
        ]
    }

    fn entity_names(&self) -> Vec<String> {
        self.inner.world.entities.iter().map(|e| e.name.clone()).collect()
    }

    fn is_enemy_entity(&self, name: &str) -> bool {
        self.inner
            .world
            .get_entity(name)
            .is_some_and(|e| e.is_enemy)
    }

    fn all_enemy_names(&self) -> Vec<String> {
        self.inner
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy)
            .map(|e| e.name.clone())
            .collect()
    }

    /// 诊断用：返回最近 N 条动作记录 (turn_id, actor, av, action_kind, ability_name, damage)。
    fn recent_turn_events(&self, n: usize) -> Vec<(i64, String, f64, String, String, f64)> {
        let log = &self.inner.turn_log;
        let start = log.len().saturating_sub(n);
        log[start..]
            .iter()
            .map(|r| {
                (
                    r.turn_id,
                    r.actor_name.clone(),
                    r.av,
                    r.action_kind.clone(),
                    r.ability_name.clone(),
                    r.damage_dealt,
                )
            })
            .collect()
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
            .enqueue_insert_action(PendingInsertAction {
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
        team_block_rate=1.0,
        team_block_max=0.0,
        team_block_cur=0.0,
        team_block_predicate_json=None,
        stacked_weaknesses=None,
        weak_resistance_deltas=None,
        stacked_status_resistance=None,
        disabled_skill_types=None,
    ))]
    #[allow(clippy::too_many_arguments)]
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
        team_block_rate: f64,
        team_block_max: f64,
        team_block_cur: f64,
        team_block_predicate_json: Option<String>,
        stacked_weaknesses: Option<HashMap<String, Vec<(String, Vec<String>)>>>,
        weak_resistance_deltas: Option<HashMap<String, Vec<(String, String, f64)>>>,
        stacked_status_resistance: Option<HashMap<String, Vec<(String, f64)>>>,
        disabled_skill_types: Option<Vec<String>>,
    ) -> u64 {
        let inst = VmModifierInstance {
            uid,
            spawn_order,
            name,
            caster_id,
            owner_id,
            ability_name: ability_name.to_string(),
            reference_mod_name: String::new(),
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
            team_block_rate,
            team_block_max,
            team_block_cur,
            team_block_predicate: team_block_predicate_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
            single_block_max: 0.0,
            single_block_cur: 0.0,
            saved_toughness_dmg_reduction: None,
            attached_departed: false,
            attached_departed_targets: FxHashSet::default(),
            attached_unselectable: false,
            attached_unselectable_targets: FxHashSet::default(),
            attached_unselectable_team_entries: Vec::new(),
            enabled_negative_hp: false,
            enabled_negative_hp_targets: FxHashSet::default(),
            applied_lock_action_delay: false,
            stacked_weaknesses: stacked_weaknesses.unwrap_or_default().into_iter().collect(),
            weak_resistance_deltas: weak_resistance_deltas.unwrap_or_default().into_iter().collect(),
            stacked_status_resistance: stacked_status_resistance.unwrap_or_default().into_iter().collect(),
            disabled_skill_types: disabled_skill_types.unwrap_or_default().into_iter().collect(),
            allowed_insert_custom_tags: FxHashSet::default(),
            attached_crazy_ai_behaviors: FxHashMap::default(),
            attached_blocked_commands: FxHashMap::default(),
            stacked_red_stance: (0.0, 0),
            destroyed: false,
            stats_detached: false,
            caster_snapshot: None,
        };
        let bundle = self.inner.world.bundle.clone();
        self.inner
            .world
            .modifier_engine
            .restore_modifier_instance(&bundle, inst)
    }

    #[pyo3(signature = (name, current_hp, energy, current_toughness, is_broken=false, distance_remaining=10000.0, shield=0.0, locked_hp_thresholds=None, max_red_stance=0.0, current_red_stance=0.0, red_stance_count=0, base_red_stance_count=0, red_stance_active=false, base_weaknesses=None, protected_weaknesses=None, base_damage_res=None, toughness_locked=None, current_stance_count=None, max_stance_count=None))]
    #[allow(clippy::too_many_arguments)]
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
        max_red_stance: f64,
        current_red_stance: f64,
        red_stance_count: i32,
        base_red_stance_count: i32,
        red_stance_active: bool,
        base_weaknesses: Option<Vec<String>>,
        protected_weaknesses: Option<Vec<String>>,
        base_damage_res: Option<HashMap<String, f64>>,
        toughness_locked: Option<bool>,
        current_stance_count: Option<i32>,
        max_stance_count: Option<i32>,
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
        e.max_red_stance = max_red_stance;
        e.current_red_stance = current_red_stance;
        e.red_stance_count = red_stance_count;
        e.base_red_stance_count = base_red_stance_count;
        e.red_stance_active = red_stance_active;
        if let Some(bw) = base_weaknesses {
            e.base_weaknesses = Some(bw);
        }
        if let Some(pw) = protected_weaknesses {
            e.protected_weaknesses = pw.into_iter().collect();
        }
        if let Some(bdr) = base_damage_res {
            e.base_damage_res = Some(bdr.into_iter().collect());
        }
        if let Some(tl) = toughness_locked {
            e.toughness_locked = tl;
        }
        if let Some(msc) = max_stance_count {
            e.max_stance_count = msc.max(1);
        }
        if let Some(csc) = current_stance_count {
            e.current_stance_count = csc.max(0);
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
            Some("MEMOSPRITE_SKILL") | Some("MemospriteSkill") | Some("Servant") => Some(ActionKind::MemospriteSkill),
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

    fn peek_landing_av(&mut self) -> f64 {
        self.inner.peek_landing_av()
    }

    fn peek_next_actor(&mut self) -> Option<String> {
        self.inner.peek_next_actor()
    }

    fn advance_clock(&mut self, delta_av: f64) {
        self.inner.advance_clock(delta_av);
    }

    fn advance_to_next_turn(&mut self) -> PyResult<Option<String>> {
        self.inner
            .advance_to_next_turn()
            .map_err(PyValueError::new_err)
    }

    #[pyo3(signature = (action_override=None, target_ids=None))]
    fn execute_current_turn(
        &mut self,
        action_override: Option<&str>,
        target_ids: Option<Vec<String>>,
    ) -> PyResult<Option<String>> {
        let act = match action_override {
            Some("Skip") => {
                if let Some(cur) = self.inner.world.current_turn_entity.clone() {
                    if let Some(e) = self.inner.world.get_entity_mut(&cur) {
                        e.skip_current_turn = true;
                    }
                }
                None
            }
            Some("Basic") | Some("Normal") | Some("A") => Some(ActionKind::Basic),
            Some("Skill") | Some("BPSkill") | Some("E") => Some(ActionKind::Skill),
            Some("MEMOSPRITE_SKILL") | Some("MemospriteSkill") | Some("Servant") => Some(ActionKind::MemospriteSkill),
            _ => None,
        };
        self.inner
            .execute_current_turn(act, target_ids)
            .map_err(PyValueError::new_err)
    }

    fn can_cast_ultimate(&self, actor_name: &str) -> bool {
        self.inner.can_cast_ultimate(actor_name)
    }

    fn current_turn_entity(&self) -> Option<String> {
        self.inner.world.current_turn_entity.clone()
    }

    fn living_enemies(&self) -> Vec<String> {
        self.inner
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy && !e.is_countdown && (e.current_hp > 0.0 || e.is_infinite_hp))
            .map(|e| e.name.clone())
            .collect()
    }

    fn living_allies(&self) -> Vec<String> {
        self.inner
            .world
            .entities
            .iter()
            .filter(|e| !e.is_enemy && !e.is_countdown && !e.is_stage_controller && (e.current_hp > 0.0 || e.is_infinite_hp))
            .map(|e| e.name.clone())
            .collect()
    }

    fn set_crit_oracle(&mut self, entries: Vec<(f64, String, String, String, bool)>) {
        self.inner.world.oracle.crit_oracle_queues.clear();
        for (av, atk_base, ab_nm, tgt_nm, is_crit) in entries {
            let av_cents = (av * 100.0).round() as i64;
            self.inner
                .world
                .oracle
                .crit_oracle_queues
                .entry((av_cents, atk_base))
                .or_default()
                .push((is_crit, ab_nm, tgt_nm));
        }
    }

    fn set_enemy_target_plan(&mut self, entries: Vec<(f64, String, Vec<Vec<String>>)>) {
        self.inner.world.oracle.enemy_target_plan = entries.clone();
        self.inner.enemy_target_plan = entries;
    }

    fn set_enemy_retarget_oracle(&mut self, entries: Vec<(f64, String, String, bool)>) {
        *self.inner.world.oracle.enemy_retarget_oracle.borrow_mut() = entries
            .into_iter()
            .map(|(av, c, v, sv)| (av, c, v, sv, false))
            .collect();
    }

    fn set_battle_event_retarget_oracle(&mut self, entries: Vec<(f64, String)>) {
        *self.inner.world.oracle.battle_event_retarget_oracle.borrow_mut() = entries
            .into_iter()
            .map(|(av, v)| (av, v, false))
            .collect();
    }

    fn set_mod_add_retarget_oracle(&mut self, entries: Vec<(f64, String, String, String)>) {
        *self.inner.world.oracle.mod_add_retarget_oracle.borrow_mut() = entries
            .into_iter()
            .map(|(av, c, o, m)| (av, c, o, m, false))
            .collect();
    }

    fn set_enemy_death_order_oracle(&mut self, entries: Vec<(f64, String)>) {
        self.inner.world.oracle.enemy_death_order_oracle = entries;
    }

    fn set_ally_retarget_oracle(&mut self, entries: Vec<(f64, i32, i32)>, enemy_uids: Vec<i32>) {
        *self.inner.world.oracle.ally_retarget_oracle.borrow_mut() = entries
            .into_iter()
            .map(|(av, cuid, auid)| (av, cuid, auid, false))
            .collect();
        self.inner.world.oracle.ally_retarget_enemy_uids = enemy_uids.into_iter().collect();
    }

    fn set_battle_event_action_plan(&mut self, entries: Vec<(f64, i32, i32, String)>) {
        self.inner.set_battle_event_action_plan(entries);
    }

    fn set_replay_aha_plan(
        &mut self,
        entries: Vec<(f64, f64, Vec<(String, String, bool)>)>,
    ) {
        self.inner.set_replay_aha_plan(entries);
    }

    fn set_enemy_attack_skip_plan(&mut self, entries: Vec<(f64, String)>) {
        self.inner.set_enemy_attack_skip_plan(entries);
    }

    fn set_enemy_windwalk_plan(
        &mut self,
        windwalk_names: Vec<String>,
        windwalk_events: Vec<(f64, String)>,
    ) {
        self.inner
            .set_enemy_windwalk_plan(windwalk_names, windwalk_events);
    }

    fn peek_next_aha_av(&self, now0: f64, landing_av: f64) -> Option<f64> {
        self.inner.peek_next_aha_av(now0, landing_av)
    }

    fn fire_due_aha_turns(&mut self) -> PyResult<usize> {
        self.inner
            .fire_due_aha_turns()
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e))
    }

    fn set_random_config_oracle(
        &mut self,
        entries: Vec<(f64, i32, usize)>,
        enemy_uid_by_name: Vec<(String, i32)>,
    ) {
        *self.inner.world.oracle.random_config_oracle.borrow_mut() = entries
            .into_iter()
            .map(|(av, uid, br)| (av, uid, br, false))
            .collect();
        self.inner.world.oracle.enemy_uid_by_name = enemy_uid_by_name.into_iter().collect();
    }

    fn set_random_chance_oracle(&mut self, enabled: bool, entries: Vec<(f64, i32)>) {
        self.inner.world.oracle.random_chance_oracle_enabled = enabled;
        *self.inner.world.oracle.random_chance_oracle.borrow_mut() = entries
            .into_iter()
            .map(|(av, uid)| (av, uid, false))
            .collect();
    }

    fn set_v2_modifier_oracle(&mut self, enabled: bool, events: Vec<(f64, String, String, String)>) {
        self.inner.world.oracle.v2_modifier_oracle_enabled = enabled;
        self.inner.world.oracle.v2_modifier_oracle_events = events
            .into_iter()
            .map(|(av, c, o, m)| (av, c, o, m, false))
            .collect();
    }

    fn set_v2_modifier_timeline(
        &mut self,
        timeline: Vec<(f64, bool, String, String, String, i32, Vec<String>)>,
    ) {
        *self.inner.world.oracle.v2_modifier_timeline.borrow_mut() = timeline
            .into_iter()
            .map(|(av, is_resist, c, o, m, layer, flags)| {
                (av, is_resist, c, o, m, layer, flags, false)
            })
            .collect();
    }

    fn set_v2_enemy_advance_avs(&mut self, avs: Vec<f64>) {
        self.inner.world.oracle.v2_enemy_advance_avs = avs;
    }

    fn set_v2_enemy_spawns(&mut self, spawns: Vec<(f64, i32, String)>) {
        self.inner.world.oracle.v2_enemy_spawns = spawns;
        self.inner.world.oracle.used_v2_spawn_indices.clear();
    }

    fn infinite_spawn_diag(&self, target_av: f64, av_window: f64) -> Vec<(f64, String, usize, Vec<i32>)> {
        self.inner
            .world
            .diag
            .infinite_spawn_diag
            .iter()
            .filter(|(av, _, _, _)| (*av - target_av).abs() <= av_window)
            .cloned()
            .collect()
    }

    fn defer_kill_diag(&self, target_av: f64, av_window: f64) -> Vec<(f64, String, String, bool, bool, String)> {
        self.inner
            .world
            .diag
            .defer_kill_diag
            .iter()
            .filter(|(av, _, _, _, _, _)| (*av - target_av).abs() <= av_window)
            .cloned()
            .collect()
    }

    fn debuff_stack_diag(&self, target_av: f64, av_window: f64) -> Vec<(f64, String, String, String)> {
        self.inner
            .world
            .diag
            .debuff_stack_diag
            .iter()
            .filter(|(av, _, _, _)| (*av - target_av).abs() <= av_window)
            .cloned()
            .collect()
    }

    fn set_diag_trace_enabled(&mut self, enabled: bool) {
        self.inner.world.diag.trace_enabled = enabled;
    }

    fn delay_diag(
        &self,
        target_av: f64,
        av_window: f64,
    ) -> Vec<(f64, String, f64, f64, String, String, Vec<String>)> {
        self.inner
            .world
            .diag
            .delay_diag
            .iter()
            .filter(|(av, _, _, _, _, _, _)| (*av - target_av).abs() <= av_window)
            .cloned()
            .collect()
    }

    fn set_character_id_groups(&mut self, groups: std::collections::HashMap<String, Vec<i32>>) {
        self.inner.world.character_id_groups = groups
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();
    }

    #[allow(clippy::type_complexity)]
    fn set_maze_buff_abilities(&mut self, entries: Vec<(i64, Vec<(String, Vec<f64>)>)>) {
        self.inner.world.maze_buff_abilities = entries.into_iter().collect();
    }

    fn set_card_buff_selection_oracle(
        &mut self,
        confirmed_light: Vec<(f64, i64)>,
        observed_dark: Vec<(f64, i64)>,
    ) {
        self.inner.world.oracle.card_buff_confirmed_light = confirmed_light;
        self.inner.world.oracle.card_buff_observed_dark = observed_dark;
    }

    fn set_action_delay_chance_oracle(&mut self, entries: Vec<(f64, i32, f64)>) {
        self.inner.world.oracle.enemy_action_delay_deltas = entries
            .into_iter()
            .map(|(av, uid, val)| (av, uid, val, false))
            .collect();
    }

    fn set_common_skill_pools(&mut self, pools_json: &str) -> PyResult<()> {
        let parsed: std::collections::HashMap<String, Vec<::hsr_kernel::vm::executor::CommonSkillDef>> =
            serde_json::from_str(pools_json).map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!("invalid common_skill_pools JSON: {e}"))
            })?;
        self.inner.world.common_skill_pools = parsed.into_iter().collect();
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    #[pyo3(signature = (ults, turn_meta, player_actors, enemy_names, actor_actions=None, servant_actions=None, servant_skill02_ids=None, timeline_turn_seqs=None))]
    fn set_replay_plan(
        &mut self,
        ults: Vec<(usize, f64, String, String, i32, String, i32, bool, Option<Vec<String>>)>,
        turn_meta: Vec<(usize, f64, String, i32)>,
        player_actors: Vec<String>,
        enemy_names: Vec<String>,
        actor_actions: Option<Vec<(usize, f64, String, String, i32, Option<Vec<String>>)>>,
        servant_actions: Option<Vec<(usize, f64, String, String, i32, Option<Vec<String>>)>>,
        servant_skill02_ids: Option<std::collections::HashMap<String, i32>>,
        timeline_turn_seqs: Option<Vec<i32>>,
    ) {
        use ::hsr_kernel::simulator::{ReplayActionEntry, ReplayPlan, ReplayTurnMeta, ReplayUltEntry};
        let mut actor_queues: ::rustc_hash::FxHashMap<String, std::collections::VecDeque<ReplayActionEntry>> =
            Default::default();
        for (master_idx, av, actor, kind, skill_id, target_ids) in actor_actions.unwrap_or_default() {
            actor_queues
                .entry(actor.clone())
                .or_default()
                .push_back(ReplayActionEntry {
                    master_idx,
                    av,
                    actor,
                    kind,
                    skill_id,
                    target_ids,
                });
        }
        let mut servant_insert_queues: ::rustc_hash::FxHashMap<String, std::collections::VecDeque<ReplayActionEntry>> =
            Default::default();
        for (master_idx, av, actor, kind, skill_id, target_ids) in servant_actions.unwrap_or_default() {
            servant_insert_queues
                .entry(actor.clone())
                .or_default()
                .push_back(ReplayActionEntry {
                    master_idx,
                    av,
                    actor,
                    kind,
                    skill_id,
                    target_ids,
                });
        }
        let plan = ReplayPlan {
            ult_queue: ults
                .into_iter()
                .map(
                    |(master_idx, av, actor, kind, skill_id, turn_owner, turn_seq, between_enemy_sub_actions, target_ids)| {
                        ReplayUltEntry {
                            master_idx,
                            av,
                            actor,
                            kind,
                            skill_id,
                            turn_owner,
                            turn_seq,
                            between_enemy_sub_actions,
                            target_ids,
                        }
                    },
                )
                .collect(),
            turn_meta: turn_meta
                .into_iter()
                .map(|(master_idx, av, actor, turn_seq)| ReplayTurnMeta {
                    master_idx,
                    av,
                    actor,
                    turn_seq,
                })
                .collect(),
            fired_master: Default::default(),
            player_actors: player_actors.into_iter().collect(),
            enemy_names: enemy_names.into_iter().collect(),
            actor_queues,
            servant_insert_queues,
            servant_skill02_ids: servant_skill02_ids
                .unwrap_or_default()
                .into_iter()
                .collect(),
            timeline_turn_seqs: timeline_turn_seqs.unwrap_or_default(),
            ults_matched: 0,
            turns_matched: 0,
            sp_granted: 0,
            ult_energy_granted: 0.0,
            popped_turns: Vec::new(),
        };
        self.inner.set_replay_plan(plan);
    }

    fn mark_replay_master_fired(&mut self, master_idx: usize) {
        self.inner.mark_replay_master_fired(master_idx);
    }

    #[pyo3(signature = (actor_name, require_due=false))]
    fn pop_replay_actor_decision(
        &mut self,
        actor_name: &str,
        require_due: bool,
    ) -> Option<(String, Option<Vec<String>>)> {
        let (kind, tgts) = self.inner.pop_replay_actor_decision(actor_name, require_due)?;
        let kind_str = match kind {
            ActionKind::Skill => "Skill",
            ActionKind::Ultimate => "Ultimate",
            ActionKind::MemospriteSkill => "MEMOSPRITE_SKILL",
            _ => "Basic",
        };
        Some((kind_str.to_string(), tgts))
    }

    fn should_fire_pre_turn_ults(&self, actor_name: &str) -> bool {
        self.inner.should_fire_pre_turn_ults(actor_name)
    }

    #[pyo3(signature = (check_av=None))]
    fn peek_replay_ult(&mut self, check_av: Option<f64>) -> Option<(usize, f64, String, String, bool)> {
        self.inner.peek_replay_ult(check_av)
    }

    #[pyo3(signature = (allow_cur_enemy=false))]
    fn replay_fire_due_ults(&mut self, allow_cur_enemy: bool) -> PyResult<()> {
        self.inner
            .replay_fire_due_ults(allow_cur_enemy)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    fn replay_drain_remaining_ults(&mut self, av_budget: f64) -> PyResult<()> {
        self.inner
            .replay_drain_remaining_ults(av_budget)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    fn replay_ults_matched(&self) -> usize {
        self.inner.replay_ults_matched()
    }

    fn replay_turns_matched(&self) -> usize {
        self.inner.replay_turns_matched()
    }

    fn drain_replay_popped_turns(&mut self) -> Vec<(String, String, usize, f64, f64)> {
        self.inner.drain_replay_popped_turns()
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

    fn entity_modifier_layers(&self, owner: &str) -> Vec<(String, i32, i32)> {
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
                    .map(|m| (m.name.clone(), m.layer, m.max_layer))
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

    fn damage_log_records_full(
        &self,
    ) -> Vec<(f64, String, String, String, String, String, f64, f64, bool, bool)> {
        self.inner
            .world
            .damage_log
            .iter()
            .map(|r| {
                (
                    r.av,
                    r.attacker_id.clone(),
                    r.target_id.clone(),
                    r.ability_name.clone(),
                    r.element.clone(),
                    r.skill_type.clone(),
                    r.breakdown.final_damage,
                    r.toughness_damage,
                    r.breakdown.is_crit,
                    r.is_dot,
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

    #[pyo3(signature = (target_av=None, tol=0.05))]
    fn damage_diag_records(
        &self,
        target_av: Option<f64>,
        tol: f64,
    ) -> Vec<PyDamageDiagRecord> {
        let recs = match target_av {
            Some(av) => ::hsr_kernel::diag::filter_damage_diag_by_av(
                &self.inner.world.damage_log,
                av,
                tol,
            ),
            None => ::hsr_kernel::diag::collect_damage_diag(&self.inner.world.damage_log),
        };
        recs.into_iter().map(PyDamageDiagRecord::from).collect()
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
            ..WaveSpec::default()
        });
    }

    #[pyo3(signature = (ability=None))]
    fn set_active_wave_ability(&mut self, ability: Option<String>) {
        self.inner.set_active_wave_ability(ability);
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        wave_index,
        is_moc=true,
        is_infinite_wave=false,
        infinite_wave_max_count=0,
        infinite_wave_max_field=5,
        wave_ability=None,
        wave_ability_params=vec![],
        clear_previous_ability=false,
    ))]
    fn configure_pending_wave(
        &mut self,
        wave_index: i32,
        is_moc: bool,
        is_infinite_wave: bool,
        infinite_wave_max_count: usize,
        infinite_wave_max_field: usize,
        wave_ability: Option<String>,
        wave_ability_params: Vec<f64>,
        clear_previous_ability: bool,
    ) {
        self.inner.configure_pending_wave(
            wave_index,
            is_moc,
            is_infinite_wave,
            infinite_wave_max_count,
            infinite_wave_max_field,
            wave_ability,
            wave_ability_params,
            clear_previous_ability,
        );
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        wave_index,
        monster_id,
        monster_template_id=0,
        elite_group=0,
        name="Enemy".to_string(),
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
        max_phase=1,
        phase_max_hps=None,
        phase_max_toughnesses=None,
        stance_count=1,
    ))]
    fn add_pending_wave_enemy(
        &mut self,
        wave_index: i32,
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
        max_phase: i32,
        phase_max_hps: Option<Vec<f64>>,
        phase_max_toughnesses: Option<Vec<f64>>,
        stance_count: i32,
    ) {
        let ph_hps = phase_max_hps.unwrap_or_default();
        let eff_max_phase = max_phase.max(ph_hps.len() as i32).max(1);
        self.inner.add_pending_wave_enemy_blueprint(
            wave_index,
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
                max_phase: eff_max_phase,
                phase_max_hps: ph_hps,
                phase_max_toughnesses: phase_max_toughnesses.unwrap_or_default(),
                stance_count: stance_count.max(1),
                summon_ids: Vec::new(),
            },
            elite_group,
        );
    }

    #[pyo3(signature = (wave_index, monster_id, max_phase=1, phase_max_hps=None, phase_max_toughnesses=None))]
    fn set_pending_wave_enemy_phases(
        &mut self,
        wave_index: i32,
        monster_id: i32,
        max_phase: i32,
        phase_max_hps: Option<Vec<f64>>,
        phase_max_toughnesses: Option<Vec<f64>>,
    ) {
        self.inner.set_pending_wave_enemy_phases(
            wave_index,
            monster_id,
            max_phase,
            phase_max_hps.unwrap_or_default(),
            phase_max_toughnesses.unwrap_or_default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (
        wave_index,
        monster_id,
        monster_template_id=0,
        name="Summon".to_string(),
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
        max_phase=1,
        phase_max_hps=None,
        phase_max_toughnesses=None,
        stance_count=1,
    ))]
    fn add_pending_wave_summon_blueprint(
        &mut self,
        wave_index: i32,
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
        max_phase: i32,
        phase_max_hps: Option<Vec<f64>>,
        phase_max_toughnesses: Option<Vec<f64>>,
        stance_count: i32,
    ) {
        let ph_hps = phase_max_hps.unwrap_or_default();
        let eff_max_phase = max_phase.max(ph_hps.len() as i32).max(1);
        self.inner.add_pending_wave_summon_blueprint(
            wave_index,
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
                max_phase: eff_max_phase,
                phase_max_hps: ph_hps,
                phase_max_toughnesses: phase_max_toughnesses.unwrap_or_default(),
                stance_count: stance_count.max(1),
                summon_ids: Vec::new(),
            },
        );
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

#[pyclass(name = "DamageDiagRecord")]
#[derive(Clone)]
struct PyDamageDiagRecord {
    #[pyo3(get)]
    av: f64,
    #[pyo3(get)]
    actor: String,
    #[pyo3(get)]
    target: String,
    #[pyo3(get)]
    ability: String,
    #[pyo3(get)]
    element: String,
    #[pyo3(get)]
    skill_type: String,
    #[pyo3(get)]
    attack_type: String,
    #[pyo3(get)]
    base: f64,
    #[pyo3(get)]
    dmg_boost: f64,
    #[pyo3(get)]
    def_mult: f64,
    #[pyo3(get)]
    res_mult: f64,
    #[pyo3(get)]
    vuln_mult: f64,
    #[pyo3(get)]
    dmg_red: f64,
    #[pyo3(get)]
    broken: f64,
    #[pyo3(get)]
    crit: f64,
    #[pyo3(get)]
    is_crit: bool,
    #[pyo3(get)]
    is_dot: bool,
    #[pyo3(get)]
    toughness_damage: f64,
    #[pyo3(get)]
    final_dmg: f64,
    #[pyo3(get)]
    raw_dmg_boost: f64,
    #[pyo3(get)]
    def_shred: f64,
    #[pyo3(get)]
    eff_res: f64,
    #[pyo3(get)]
    elation_point_num: f64,
    #[pyo3(get)]
    punchline_mult: f64,
}

impl From<::hsr_kernel::diag::DamageDiagRecord> for PyDamageDiagRecord {
    fn from(r: ::hsr_kernel::diag::DamageDiagRecord) -> Self {
        Self {
            av: r.av,
            actor: r.actor,
            target: r.target,
            ability: r.ability,
            element: r.element,
            skill_type: r.skill_type,
            attack_type: r.attack_type,
            base: r.base,
            dmg_boost: r.dmg_boost,
            def_mult: r.def_mult,
            res_mult: r.res_mult,
            vuln_mult: r.vuln_mult,
            dmg_red: r.dmg_red,
            broken: r.broken,
            crit: r.crit,
            is_crit: r.is_crit,
            is_dot: r.is_dot,
            toughness_damage: r.toughness_damage,
            final_dmg: r.final_dmg,
            raw_dmg_boost: r.raw_dmg_boost,
            def_shred: r.def_shred,
            eff_res: r.eff_res,
            elation_point_num: r.elation_point_num,
            punchline_mult: r.punchline_mult,
        }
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
    m.add_class::<PyDamageDiagRecord>()?;
    m.add_class::<PyStatusManager>()?;
    m.add_class::<PyActionScheduler>()?;
    m.add_class::<PyCompiledAbilityBundle>()?;
    m.add_class::<PyModifierEngine>()?;
    m.add_class::<PyBattleWorld>()?;
    m.add_class::<PyTurnSimulator>()?;
    Ok(())
}
