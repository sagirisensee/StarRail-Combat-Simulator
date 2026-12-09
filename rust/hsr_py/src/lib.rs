//! PyO3 Python extension exposing `hsr_kernel` to `StarRail-Combat-Simulator`.

use ::hsr_kernel::damage::{self, CritMode, DamageBreakdown, DamageInput};
use ::hsr_kernel::expr::{self, CompiledPostfixExpr, HashResolver};
use ::hsr_kernel::priority_table;
use ::hsr_kernel::sp::SkillPointManager;
use pyo3::exceptions::{PyKeyError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyMapping};
use rustc_hash::FxHashMap;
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
    Ok(())
}
