//! Official ConfigAbility `PostfixExpr` reverse-Polish bytecode evaluator
//! and `.NET` 32-bit interleaved string hash (`dotnet_hash`).
//!
//! 1-to-1 semantic parity with `simulator/vm/expr.py`:
//! - Modern bytecode (`ops.last() == Some(&17)`): ops 0..=17
//! - Legacy bytecode (`ops.last() == Some(&10)`): ops 0..=10
//! - All 11 builtin math functions (`min, max, clamp, clamp01, floor, ceil, round, abs, pow, int, mod`)
//!   with exact Python `round` (ties-to-even) and Python floored `mod` semantics.

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::BuildHasher;

/// Computes the signed 32-bit `.NET` interleaved 5381 string hash used by
/// official `DynamicKey` / `TriggerKey` / `PostfixExpr` builtin function hashes.
///
/// Matches `simulator/vm/expr.py::dotnet_hash` bit-for-bit across all Unicode strings
/// (iterating over Unicode scalar values `char` as Python `ord(s[i])` does).
#[inline]
pub fn dotnet_hash(s: &str) -> i32 {
    let mut h1: u32 = 5381;
    let mut h2: u32 = 5381;
    let mut iter = s.chars();
    while let Some(c1) = iter.next() {
        h1 = (h1.wrapping_shl(5).wrapping_add(h1)) ^ (c1 as u32);
        if let Some(c2) = iter.next() {
            h2 = (h2.wrapping_shl(5).wrapping_add(h2)) ^ (c2 as u32);
        }
    }
    h1.wrapping_add(h2.wrapping_mul(1566083941)) as i32
}

// Precomputed compile-time hashes for the 11 builtin functions.
// Verified in unit tests against `dotnet_hash(name)`.
const fn const_dotnet_hash_ascii(bytes: &[u8]) -> i32 {
    let mut h1: u32 = 5381;
    let mut h2: u32 = 5381;
    let mut i = 0;
    while i < bytes.len() {
        h1 = (h1.wrapping_shl(5).wrapping_add(h1)) ^ (bytes[i] as u32);
        if i + 1 < bytes.len() {
            h2 = (h2.wrapping_shl(5).wrapping_add(h2)) ^ (bytes[i + 1] as u32);
        }
        i += 2;
    }
    h1.wrapping_add(h2.wrapping_mul(1566083941)) as i32
}

pub const HASH_MIN: i32 = const_dotnet_hash_ascii(b"min");
pub const HASH_MAX: i32 = const_dotnet_hash_ascii(b"max");
pub const HASH_CLAMP: i32 = const_dotnet_hash_ascii(b"clamp");
pub const HASH_CLAMP01: i32 = const_dotnet_hash_ascii(b"clamp01");
pub const HASH_FLOOR: i32 = const_dotnet_hash_ascii(b"floor");
pub const HASH_CEIL: i32 = const_dotnet_hash_ascii(b"ceil");
pub const HASH_ROUND: i32 = const_dotnet_hash_ascii(b"round");
pub const HASH_ABS: i32 = const_dotnet_hash_ascii(b"abs");
pub const HASH_POW: i32 = const_dotnet_hash_ascii(b"pow");
pub const HASH_INT: i32 = const_dotnet_hash_ascii(b"int");
pub const HASH_MOD: i32 = const_dotnet_hash_ascii(b"mod");

/// Exact Python floored modulo (`a % b` in Python, sign follows divisor `b`).
#[inline]
fn py_mod(a: f64, b: f64) -> f64 {
    if b == 0.0 {
        return 0.0;
    }
    let r = a % b;
    if r != 0.0 && (r < 0.0) != (b < 0.0) {
        r + b
    } else {
        r
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprError {
    Base64Decode(String),
    UnknownBuiltinHash(i32),
    ArityMismatch { expected: usize, got: usize },
    UnsupportedOpCode { op: u8, is_legacy: bool },
    StackUnderflow,
    StackOverflow,
    TruncatedBytecode,
}

impl std::fmt::Display for ExprError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExprError::Base64Decode(e) => write!(f, "base64 decode error: {e}"),
            ExprError::UnknownBuiltinHash(h) => write!(f, "unknown PostfixExpr builtin hash: {h}"),
            ExprError::ArityMismatch { expected, got } => {
                write!(f, "PostfixExpr arity mismatch: got {got}, expected {expected}")
            }
            ExprError::UnsupportedOpCode { op, is_legacy } => {
                write!(f, "unsupported PostfixExpr OpCode: {op} (legacy={is_legacy})")
            }
            ExprError::StackUnderflow => write!(f, "PostfixExpr stack underflow"),
            ExprError::StackOverflow => write!(f, "PostfixExpr stack overflow"),
            ExprError::TruncatedBytecode => write!(f, "PostfixExpr truncated bytecode"),
        }
    }
}

impl std::error::Error for ExprError {}

/// Pre-decoded `PostfixExpr` bytecode object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledPostfixExpr {
    pub ops: Vec<u8>,
    pub fixed_values: Vec<f64>,
    pub dynamic_hashes: Vec<i32>,
    pub is_legacy: bool,
}

impl CompiledPostfixExpr {
    pub fn new(ops: Vec<u8>, fixed_values: Vec<f64>, dynamic_hashes: Vec<i32>) -> Self {
        let is_legacy = matches!(ops.last(), Some(&10));
        Self {
            ops,
            fixed_values,
            dynamic_hashes,
            is_legacy,
        }
    }

    pub fn from_base64(
        op_codes_b64: &str,
        fixed_values: Vec<f64>,
        dynamic_hashes: Vec<i32>,
    ) -> Result<Self, ExprError> {
        let ops = if op_codes_b64.is_empty() {
            Vec::new()
        } else {
            BASE64_STANDARD
                .decode(op_codes_b64)
                .map_err(|e| ExprError::Base64Decode(e.to_string()))?
        };
        Ok(Self::new(ops, fixed_values, dynamic_hashes))
    }
}

/// Trait for resolving dynamic variable hashes during expression evaluation.
pub trait HashResolver {
    fn resolve(&mut self, hash: i32) -> f64;
}

impl<S: BuildHasher> HashResolver for HashMap<i32, f64, S> {
    #[inline]
    fn resolve(&mut self, hash: i32) -> f64 {
        self.get(&hash).copied().unwrap_or(0.0)
    }
}

impl<S: BuildHasher> HashResolver for &HashMap<i32, f64, S> {
    #[inline]
    fn resolve(&mut self, hash: i32) -> f64 {
        self.get(&hash).copied().unwrap_or(0.0)
    }
}

impl<F: FnMut(i32) -> f64> HashResolver for F {
    #[inline]
    fn resolve(&mut self, hash: i32) -> f64 {
        (self)(hash)
    }
}

#[derive(Debug, Clone, Copy)]
enum StackVal {
    Num(f64),
    HashRef(i32),
}

impl StackVal {
    #[inline]
    fn resolve<R: HashResolver>(self, resolver: &mut R) -> f64 {
        match self {
            StackVal::Num(v) => v,
            StackVal::HashRef(h) => resolver.resolve(h),
        }
    }
}

const MAX_STACK: usize = 64;

#[inline]
fn call_builtin(fn_hash: i32, args: &[f64]) -> Result<f64, ExprError> {
    match fn_hash {
        HASH_MIN => {
            if args.len() != 2 {
                return Err(ExprError::ArityMismatch { expected: 2, got: args.len() });
            }
            Ok(args[0].min(args[1]))
        }
        HASH_MAX => {
            if args.len() != 2 {
                return Err(ExprError::ArityMismatch { expected: 2, got: args.len() });
            }
            Ok(args[0].max(args[1]))
        }
        HASH_CLAMP => {
            if args.len() != 3 {
                return Err(ExprError::ArityMismatch { expected: 3, got: args.len() });
            }
            Ok(args[1].max(args[2].min(args[0])))
        }
        HASH_CLAMP01 => {
            if args.len() != 1 {
                return Err(ExprError::ArityMismatch { expected: 1, got: args.len() });
            }
            Ok(args[0].clamp(0.0, 1.0))
        }
        HASH_FLOOR => {
            if args.len() != 1 {
                return Err(ExprError::ArityMismatch { expected: 1, got: args.len() });
            }
            Ok(args[0].floor())
        }
        HASH_CEIL => {
            if args.len() != 1 {
                return Err(ExprError::ArityMismatch { expected: 1, got: args.len() });
            }
            Ok(args[0].ceil())
        }
        HASH_ROUND => {
            if args.len() != 1 {
                return Err(ExprError::ArityMismatch { expected: 1, got: args.len() });
            }
            // Exact Python round() banker's rounding (ties to even).
            Ok(args[0].round_ties_even())
        }
        HASH_ABS => {
            if args.len() != 1 {
                return Err(ExprError::ArityMismatch { expected: 1, got: args.len() });
            }
            Ok(args[0].abs())
        }
        HASH_POW => {
            if args.len() != 2 {
                return Err(ExprError::ArityMismatch { expected: 2, got: args.len() });
            }
            Ok(args[0].powf(args[1]))
        }
        HASH_INT => {
            if args.len() != 1 {
                return Err(ExprError::ArityMismatch { expected: 1, got: args.len() });
            }
            Ok(args[0].trunc())
        }
        HASH_MOD => {
            if args.len() != 2 {
                return Err(ExprError::ArityMismatch { expected: 2, got: args.len() });
            }
            Ok(py_mod(args[0], args[1]))
        }
        _ => Err(ExprError::UnknownBuiltinHash(fn_hash)),
    }
}

/// Evaluates a pre-compiled `CompiledPostfixExpr` with zero heap allocations.
#[inline]
pub fn eval_compiled_expr<R: HashResolver>(
    expr: &CompiledPostfixExpr,
    resolver: &mut R,
) -> Result<f64, ExprError> {
    let ops = &expr.ops;
    if ops.is_empty() {
        return Ok(0.0);
    }

    let mut stack = [StackVal::Num(0.0); MAX_STACK];
    let mut sp: usize = 0;
    let legacy = expr.is_legacy;
    let n = ops.len();
    let mut i: usize = 0;

    macro_rules! push {
        ($v:expr) => {{
            if sp >= MAX_STACK {
                return Err(ExprError::StackOverflow);
            }
            stack[sp] = $v;
            sp += 1;
        }};
    }

    macro_rules! pop {
        () => {{
            if sp == 0 {
                return Err(ExprError::StackUnderflow);
            }
            sp -= 1;
            stack[sp]
        }};
    }

    while i < n {
        let op = ops[i];
        match op {
            0 => {
                if i + 1 >= n {
                    return Err(ExprError::TruncatedBytecode);
                }
                let idx = ops[i + 1] as usize;
                let v = expr.fixed_values.get(idx).copied().unwrap_or(0.0);
                push!(StackVal::Num(v));
                i += 2;
            }
            1 => {
                if i + 1 >= n {
                    return Err(ExprError::TruncatedBytecode);
                }
                let idx = ops[i + 1] as usize;
                if let Some(&h) = expr.dynamic_hashes.get(idx) {
                    push!(StackVal::HashRef(h));
                } else {
                    push!(StackVal::Num(0.0));
                }
                i += 2;
            }
            2 => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(a + b));
                i += 1;
            }
            3 => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(a - b));
                i += 1;
            }
            4 => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(a * b));
                i += 1;
            }
            5 => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(if b != 0.0 { a / b } else { 0.0 }));
                i += 1;
            }
            7 if legacy => {
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(-a));
                i += 1;
            }
            9 if legacy => {
                if i + 1 >= n {
                    return Err(ExprError::TruncatedBytecode);
                }
                let argc = ops[i + 1] as usize;
                if argc > 8 {
                    return Err(ExprError::ArityMismatch { expected: 3, got: argc });
                }
                let mut args = [0.0f64; 8];
                for k in (0..argc).rev() {
                    args[k] = pop!().resolve(resolver);
                }
                let fn_ref = pop!();
                let fn_hash = match fn_ref {
                    StackVal::HashRef(h) => h,
                    StackVal::Num(_) => return Err(ExprError::UnknownBuiltinHash(0)),
                };
                let res = call_builtin(fn_hash, &args[..argc])?;
                push!(StackVal::Num(res));
                i += 2;
            }
            10 if legacy => break,
            6 if !legacy => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(py_mod(a, b)));
                i += 1;
            }
            7 if !legacy => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(if (a - b).abs() < 1e-9 { 1.0 } else { 0.0 }));
                i += 1;
            }
            9 if !legacy => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(if a > b { 1.0 } else { 0.0 }));
                i += 1;
            }
            10 if !legacy => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(if a >= b { 1.0 } else { 0.0 }));
                i += 1;
            }
            11 if !legacy => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(if a < b { 1.0 } else { 0.0 }));
                i += 1;
            }
            12 if !legacy => {
                let b = pop!().resolve(resolver);
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(if a <= b { 1.0 } else { 0.0 }));
                i += 1;
            }
            13 if !legacy => {
                let false_val = pop!().resolve(resolver);
                let true_val = pop!().resolve(resolver);
                let cond_val = pop!().resolve(resolver);
                push!(StackVal::Num(if cond_val.abs() > 1e-9 {
                    true_val
                } else {
                    false_val
                }));
                i += 1;
            }
            14 if !legacy => {
                let a = pop!().resolve(resolver);
                push!(StackVal::Num(-a));
                i += 1;
            }
            16 if !legacy => {
                if i + 1 >= n {
                    return Err(ExprError::TruncatedBytecode);
                }
                let argc = ops[i + 1] as usize;
                if argc > 8 {
                    return Err(ExprError::ArityMismatch { expected: 3, got: argc });
                }
                let mut args = [0.0f64; 8];
                for k in (0..argc).rev() {
                    args[k] = pop!().resolve(resolver);
                }
                let fn_ref = pop!();
                let fn_hash = match fn_ref {
                    StackVal::HashRef(h) => h,
                    StackVal::Num(_) => return Err(ExprError::UnknownBuiltinHash(0)),
                };
                let res = call_builtin(fn_hash, &args[..argc])?;
                push!(StackVal::Num(res));
                i += 2;
            }
            17 if !legacy => break,
            _ => {
                return Err(ExprError::UnsupportedOpCode {
                    op,
                    is_legacy: legacy,
                })
            }
        }
    }

    if sp == 0 {
        return Ok(0.0);
    }
    Ok(stack[sp - 1].resolve(resolver))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_builtin_hashes_match_runtime() {
        assert_eq!(dotnet_hash("min"), HASH_MIN);
        assert_eq!(dotnet_hash("max"), HASH_MAX);
        assert_eq!(dotnet_hash("clamp"), HASH_CLAMP);
        assert_eq!(dotnet_hash("clamp01"), HASH_CLAMP01);
        assert_eq!(dotnet_hash("floor"), HASH_FLOOR);
        assert_eq!(dotnet_hash("ceil"), HASH_CEIL);
        assert_eq!(dotnet_hash("round"), HASH_ROUND);
        assert_eq!(dotnet_hash("abs"), HASH_ABS);
        assert_eq!(dotnet_hash("pow"), HASH_POW);
        assert_eq!(dotnet_hash("int"), HASH_INT);
        assert_eq!(dotnet_hash("mod"), HASH_MOD);
    }

    #[test]
    fn test_modern_expr_arithmetic_and_builtin() {
        // clamp(x * 2.0 + 1.0, 0.0, 5.0)
        // ops: PushHash(clamp=0), PushHash(x=1), PushFixed(2.0=0), Mul, PushFixed(1.0=1), Add,
        //      PushFixed(0.0=2), PushFixed(5.0=3), Call(3), Return(17)
        let x_hash = dotnet_hash("SkillParam_0");
        let expr = CompiledPostfixExpr::new(
            vec![1, 0, 1, 1, 0, 0, 4, 0, 1, 2, 0, 2, 0, 3, 16, 3, 17],
            vec![2.0, 1.0, 0.0, 5.0],
            vec![HASH_CLAMP, x_hash],
        );
        let mut vars = HashMap::new();
        vars.insert(x_hash, 1.5);
        assert_eq!(eval_compiled_expr(&expr, &mut vars).unwrap(), 4.0);
        vars.insert(x_hash, 10.0);
        assert_eq!(eval_compiled_expr(&expr, &mut vars).unwrap(), 5.0);
        vars.insert(x_hash, -5.0);
        assert_eq!(eval_compiled_expr(&expr, &mut vars).unwrap(), 0.0);
    }

    #[test]
    fn test_legacy_expr_and_py_round_mod() {
        // Legacy: round(2.5) == 2.0 (banker's rounding)
        let expr_round = CompiledPostfixExpr::new(
            vec![1, 0, 0, 0, 9, 1, 10],
            vec![2.5],
            vec![HASH_ROUND],
        );
        assert!(expr_round.is_legacy);
        let mut empty = HashMap::new();
        assert_eq!(eval_compiled_expr(&expr_round, &mut empty).unwrap(), 2.0);

        // Modern: (-1.0) % 3.0 == 2.0 (Python floored mod)
        let expr_mod = CompiledPostfixExpr::new(
            vec![0, 0, 14, 0, 1, 6, 17],
            vec![1.0, 3.0],
            vec![],
        );
        assert_eq!(eval_compiled_expr(&expr_mod, &mut empty).unwrap(), 2.0);
    }
}
