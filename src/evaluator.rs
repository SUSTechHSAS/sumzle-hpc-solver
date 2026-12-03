//! Expression evaluator for Sumzle equations
//!
//! This evaluator closely follows the behavior of the reference JavaScript
//! implementation, using f64 internally for arithmetic and checking for
//! integer results at the equation validation level.

use crate::types::*;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MainOperator {
    Equal,
    Greater,
    GreaterEqual,
}

#[inline]
const fn is_open_bracket_b(ch: u8) -> bool {
    matches!(ch, b'(' | b'[')
}

#[inline]
const fn is_close_bracket_b(ch: u8) -> bool {
    matches!(ch, b')' | b']')
}

#[inline]
const fn is_main_operator_b(ch: u8) -> bool {
    matches!(ch, b'=' | b'>')
}

/// Check if brackets are properly matched
pub fn check_brackets(expr: &str) -> bool {
    check_brackets_bytes(expr.as_bytes())
}

#[inline]
fn check_brackets_bytes(expr: &[u8]) -> bool {
    let mut stack: Vec<u8> = Vec::with_capacity(expr.len().min(8));
    for &ch in expr {
        if is_open_bracket_b(ch) {
            stack.push(ch);
        } else if is_close_bracket_b(ch) {
            let Some(last_open) = stack.pop() else {
                return false;
            };
            if !matches!((last_open, ch), (b'(', b')') | (b'[', b']')) {
                return false;
            }
        }
    }
    stack.is_empty()
}

/// Evaluate a mathematical expression, returning None if invalid.
/// Returns f64 to support fractional intermediate results (e.g., 7/2 = 3.5).
pub fn evaluate_expression(expr: &str) -> Option<f64> {
    evaluate_expression_bytes(expr.as_bytes())
}

#[inline]
pub(crate) fn evaluate_expression_bytes(expr: &[u8]) -> Option<f64> {
    if expr.is_empty() {
        return None;
    }

    let mut has_floor = false;
    let mut has_factorial = false;
    let mut has_permutation = false;
    for &b in expr {
        match b {
            b'[' | b']' => has_floor = true,
            b'!' => has_factorial = true,
            b'A' => has_permutation = true,
            _ => {}
        }
    }

    if !has_floor && !has_factorial && !has_permutation {
        return evaluate_arithmetic_bytes(expr);
    }

    let mut current: Cow<'_, [u8]> = Cow::Borrowed(expr);

    if has_floor {
        current = Cow::Owned(resolve_floor_brackets_bytes(current.as_ref())?);
    }

    if has_factorial {
        current = Cow::Owned(handle_factorials_bytes(current.as_ref())?);
    }

    if has_permutation {
        current = Cow::Owned(handle_permutations_bytes(current.as_ref())?);
    }

    evaluate_arithmetic_bytes(current.as_ref())
}

/// Precomputed factorials 0! ..= 12!
pub(crate) const FACTORIAL_LUT: [u64; 13] = [
    1, 1, 2, 6, 24, 120, 720, 5040, 40320, 362880, 3628800, 39916800, 479001600,
];

/// Precomputed permutations P(m, n) = m! / (m - n)! for 0 <= m, n <= 10.
/// Entries with n > m are 0 (invalid; callers check `n <= m`).
const fn build_perm_lut() -> [[u64; 11]; 11] {
    let mut lut = [[0u64; 11]; 11];
    let mut m = 0usize;
    while m <= 10 {
        let mut n = 0usize;
        let mut val = 1u64;
        while n <= m {
            lut[m][n] = val;
            if n < m {
                val *= (m - n) as u64;
            }
            n += 1;
        }
        m += 1;
    }
    lut
}

pub(crate) const PERM_LUT: [[u64; 11]; 11] = build_perm_lut();

/// Exact integer range safely representable in f64 without rounding (`2^52`).
const SAFE_I64_LIMIT: u64 = 1u64 << 52;

/// Resolve floor brackets in a solver-generated expression (no whitespace,
/// floor contents are simple `digits/digits` or valid inner expressions) into a
/// stack buffer, avoiding heap allocations on the hot path.
#[inline]
fn resolve_floor_into_stack(expr: &[u8], out: &mut [u8; 64]) -> Option<usize> {
    if expr.len() > 48 {
        return None;
    }
    let mut cur = [0u8; 64];
    let mut cur_len = expr.len();
    cur[..cur_len].copy_from_slice(expr);

    let mut iterations = 0;
    const MAX_BRACKET_ITERATIONS: usize = 10;

    while iterations < MAX_BRACKET_ITERATIONS {
        let Some(start) = cur[..cur_len].iter().rposition(|&b| b == b'[') else {
            out[..cur_len].copy_from_slice(&cur[..cur_len]);
            return Some(cur_len);
        };
        let end_rel = cur[start + 1..cur_len].iter().position(|&b| b == b']')?;
        let inner_start = start + 1;
        let inner_end = inner_start + end_rel;
        let inner = &cur[inner_start..inner_end];
        if inner.is_empty() {
            return None;
        }

        // Fast path for solver floor brackets: `digits/digits` (always non-negative).
        let floored: i64 = if let Some(val) = eval_simple_floor_inner(inner) {
            val
        } else {
            let v = evaluate_inner_expression_bytes(inner)?;
            if !v.is_finite() {
                return None;
            }
            v.floor() as i64
        };

        let mut num_buf = [0u8; 20];
        let num_len = format_i64_stack(floored, &mut num_buf);
        let tail_len = cur_len - (inner_end + 1);
        let new_len = start + num_len + tail_len;
        if new_len > 64 {
            return None;
        }
        let mut next = [0u8; 64];
        next[..start].copy_from_slice(&cur[..start]);
        next[start..start + num_len].copy_from_slice(&num_buf[..num_len]);
        next[start + num_len..new_len].copy_from_slice(&cur[inner_end + 1..cur_len]);
        cur = next;
        cur_len = new_len;
        iterations += 1;
    }

    if cur[..cur_len].contains(&b'[') {
        return None;
    }
    out[..cur_len].copy_from_slice(&cur[..cur_len]);
    Some(cur_len)
}

#[inline]
fn eval_simple_floor_inner(inner: &[u8]) -> Option<i64> {
    let mut i = 0;
    let len = inner.len();
    if i >= len || !inner[i].is_ascii_digit() {
        return None;
    }
    let num_start = i;
    let mut a: u64 = 0;
    while i < len && inner[i].is_ascii_digit() {
        a = a.checked_mul(10)?.checked_add((inner[i] - b'0') as u64)?;
        i += 1;
    }
    if i - num_start > 1 && inner[num_start] == b'0' {
        return None;
    }
    if i >= len || inner[i] != b'/' {
        return None;
    }
    i += 1;
    let den_start = i;
    if i >= len || !inner[i].is_ascii_digit() {
        return None;
    }
    let mut b: u64 = 0;
    while i < len && inner[i].is_ascii_digit() {
        b = b.checked_mul(10)?.checked_add((inner[i] - b'0') as u64)?;
        i += 1;
    }
    if i != len || (i - den_start > 1 && inner[den_start] == b'0') || b == 0 {
        return None;
    }
    Some((a / b) as i64)
}

#[inline]
fn format_i64_stack(n: i64, out: &mut [u8; 20]) -> usize {
    let mut val = n.unsigned_abs();
    let mut tmp = [0u8; 20];
    let mut idx = 20;
    if val == 0 {
        idx -= 1;
        tmp[idx] = b'0';
    } else {
        while val > 0 {
            idx -= 1;
            tmp[idx] = b'0' + (val % 10) as u8;
            val /= 10;
        }
    }
    let mut len = 0;
    if n < 0 {
        out[0] = b'-';
        len = 1;
    }
    let digits = &tmp[idx..];
    out[len..len + digits.len()].copy_from_slice(digits);
    len + digits.len()
}

/// Fast power for small integer exponents, bit-for-bit identical to `f64::powf`
/// when `base` is an integer in `[-30, 30]` and `exp` is an integer in `[0, 10]`
/// (since `30^10 = 5.9e14 < 2^53`, every intermediate product is exact in f64).
#[inline]
fn fast_pow_f64(base: f64, exp: f64) -> Option<f64> {
    if exp == 0.0 {
        return Some(1.0);
    }
    if base == 1.0 {
        return Some(1.0);
    }
    if base == 0.0 {
        return if exp > 0.0 { Some(0.0) } else { None };
    }
    let abs_b = base.abs();
    if exp >= 1024.0 && abs_b >= 2.0 {
        return None;
    }
    if exp >= 720.0 && abs_b >= 3.0 {
        return None;
    }
    if exp == exp.floor() && (0.0..=10.0).contains(&exp) && base == base.floor() && abs_b <= 30.0 {
        let mut e = exp as u32;
        let mut b = base;
        let mut acc = 1.0f64;
        while e > 0 {
            if e & 1 != 0 {
                acc *= b;
            }
            e >>= 1;
            if e > 0 {
                b *= b;
            }
        }
        return Some(acc);
    }
    if base < 0.0 && exp != exp.floor() {
        return None;
    }
    let result = base.powf(exp);
    if result.is_nan() || result.is_infinite() {
        return None;
    }
    Some(result)
}

#[inline]
fn fast_rem_f64(left: f64, right: f64) -> f64 {
    if left.abs() < right.abs() {
        return left;
    }
    if left == left.trunc()
        && right == right.trunc()
        && left.abs() < (SAFE_I64_LIMIT as f64)
        && right.abs() < (SAFE_I64_LIMIT as f64)
    {
        ((left as i64) % (right as i64)) as f64
    } else {
        left % right
    }
}

/// Evaluate a solver-generated expression and return `Some(v as i64)` iff it is
/// valid and evaluates to a finite integer. Uses a pure `i64` fast path when no
/// `/` is present (eliminating float ops, `fmod`, and `powf`), falling back to
/// `f64` on overflow or negative exponent so results are bit-for-bit identical.
#[inline]
pub(crate) fn evaluate_solver_int(expr: &[u8]) -> Option<i64> {
    if expr.is_empty() {
        return None;
    }

    let mut has_floor = false;
    let mut has_div = false;
    for &b in expr {
        if b == b'[' || b == b']' {
            has_floor = true;
        } else if b == b'/' {
            has_div = true;
        }
    }

    if has_floor {
        let mut stack_buf = [0u8; 64];
        let resolved_len = match resolve_floor_into_stack(expr, &mut stack_buf) {
            Some(len) => len,
            None => {
                let v = evaluate_expression_bytes(expr)?;
                return if is_integer(v) { Some(v as i64) } else { None };
            }
        };
        let resolved = &stack_buf[..resolved_len];
        if !resolved.contains(&b'/') {
            match eval_solver_no_floor_i64(resolved) {
                I64Eval::Int(v) => return Some(v),
                I64Eval::Invalid => return None,
                I64Eval::FallbackF64 => {}
            }
        }
        let v = eval_solver_no_floor_f64(resolved)?;
        return if is_integer(v) { Some(v as i64) } else { None };
    }

    if !has_div {
        match eval_solver_no_floor_i64(expr) {
            I64Eval::Int(v) => return Some(v),
            I64Eval::Invalid => return None,
            I64Eval::FallbackF64 => {}
        }
    }

    let v = eval_solver_no_floor_f64(expr)?;
    if is_integer(v) {
        Some(v as i64)
    } else {
        None
    }
}

/// Evaluate a solver-generated expression known to contain NO floor brackets
/// (`[`/`]`) and with known `has_div` flag.
#[inline]
pub(crate) fn evaluate_solver_int_known(
    expr: &[u8],
    has_floor: bool,
    has_div: bool,
) -> Option<i64> {
    if has_floor {
        return evaluate_solver_int(expr);
    }
    if !has_div {
        match eval_solver_no_floor_i64(expr) {
            I64Eval::Int(v) => return Some(v),
            I64Eval::Invalid => return None,
            I64Eval::FallbackF64 => {}
        }
    }
    let v = eval_solver_no_floor_f64(expr)?;
    if is_integer(v) {
        Some(v as i64)
    } else {
        None
    }
}

enum I64Eval {
    Int(i64),
    Invalid,
    FallbackF64,
}

#[inline]
fn i64_in_safe_range(v: i64) -> bool {
    v.unsigned_abs() <= SAFE_I64_LIMIT
}

#[inline]
fn eval_solver_no_floor_i64(expr: &[u8]) -> I64Eval {
    if expr.is_empty() {
        return I64Eval::Invalid;
    }
    let mut parser = SolverI64Parser {
        bytes: expr,
        pos: 0,
    };
    match parser.parse_expression() {
        I64Eval::Int(v) => {
            if parser.pos < parser.bytes.len() {
                I64Eval::Invalid
            } else {
                I64Eval::Int(v)
            }
        }
        other => other,
    }
}

struct SolverI64Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SolverI64Parser<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_expression(&mut self) -> I64Eval {
        let mut result = match self.parse_term() {
            I64Eval::Int(v) => v,
            other => return other,
        };
        loop {
            match self.peek() {
                Some(b'+') => {
                    self.pos += 1;
                    let rhs = match self.parse_term() {
                        I64Eval::Int(v) => v,
                        other => return other,
                    };
                    let Some(sum) = result.checked_add(rhs) else {
                        return I64Eval::FallbackF64;
                    };
                    if !i64_in_safe_range(sum) {
                        return I64Eval::FallbackF64;
                    }
                    result = sum;
                }
                Some(b'-') => {
                    self.pos += 1;
                    let rhs = match self.parse_term() {
                        I64Eval::Int(v) => v,
                        other => return other,
                    };
                    let Some(diff) = result.checked_sub(rhs) else {
                        return I64Eval::FallbackF64;
                    };
                    if !i64_in_safe_range(diff) {
                        return I64Eval::FallbackF64;
                    }
                    result = diff;
                }
                _ => break,
            }
        }
        I64Eval::Int(result)
    }

    fn parse_term(&mut self) -> I64Eval {
        let mut result = match self.parse_power() {
            I64Eval::Int(v) => v,
            other => return other,
        };
        loop {
            match self.peek() {
                Some(b'*') => {
                    self.pos += 1;
                    if self.peek() == Some(b'*') {
                        return I64Eval::Invalid;
                    }
                    let rhs = match self.parse_power() {
                        I64Eval::Int(v) => v,
                        other => return other,
                    };
                    let Some(prod) = result.checked_mul(rhs) else {
                        return I64Eval::FallbackF64;
                    };
                    if !i64_in_safe_range(prod) {
                        return I64Eval::FallbackF64;
                    }
                    result = prod;
                }
                Some(b'%') => {
                    self.pos += 1;
                    let rhs = match self.parse_power() {
                        I64Eval::Int(v) => v,
                        other => return other,
                    };
                    if rhs == 0 {
                        return I64Eval::Invalid;
                    }
                    result %= rhs;
                }
                _ => break,
            }
        }
        I64Eval::Int(result)
    }

    fn parse_power(&mut self) -> I64Eval {
        let base = match self.parse_unary() {
            I64Eval::Int(v) => v,
            other => return other,
        };
        if self.peek() == Some(b'^') {
            self.pos += 1;
            let exp = match self.parse_power() {
                I64Eval::Int(v) => v,
                other => return other,
            };
            if exp < 0 {
                return I64Eval::FallbackF64;
            }
            if exp == 0 {
                return I64Eval::Int(1);
            }
            if base == 0 {
                return I64Eval::Int(0);
            }
            if base == 1 {
                return I64Eval::Int(1);
            }
            if base == -1 {
                return I64Eval::Int(if (exp & 1) == 0 { 1 } else { -1 });
            }
            if exp > 52 {
                return I64Eval::FallbackF64;
            }
            let mut e = exp as u32;
            let mut b = base;
            let mut acc: i64 = 1;
            while e > 0 {
                if e & 1 != 0 {
                    let Some(next) = acc.checked_mul(b) else {
                        return I64Eval::FallbackF64;
                    };
                    if !i64_in_safe_range(next) {
                        return I64Eval::FallbackF64;
                    }
                    acc = next;
                }
                e >>= 1;
                if e > 0 {
                    let Some(next_b) = b.checked_mul(b) else {
                        return I64Eval::FallbackF64;
                    };
                    if !i64_in_safe_range(next_b) {
                        return I64Eval::FallbackF64;
                    }
                    b = next_b;
                }
            }
            I64Eval::Int(acc)
        } else {
            I64Eval::Int(base)
        }
    }

    fn parse_unary(&mut self) -> I64Eval {
        if self.peek() == Some(b'-') {
            self.pos += 1;
            match self.parse_unary() {
                I64Eval::Int(v) => I64Eval::Int(-v),
                other => other,
            }
        } else {
            self.parse_primary()
        }
    }

    #[inline]
    fn parse_digits_and_fact(
        &mut self,
        allow_leading_zero_if_rewritten: bool,
    ) -> Option<(u64, bool)> {
        let start = self.pos;
        let first = *self.bytes.get(start)?;
        if !first.is_ascii_digit() {
            return None;
        }
        let mut val = (first - b'0') as u64;
        self.pos += 1;
        while let Some(&c) = self.bytes.get(self.pos) {
            if c.is_ascii_digit() {
                val = val.checked_mul(10)?.checked_add((c - b'0') as u64)?;
                self.pos += 1;
            } else {
                break;
            }
        }
        let had_leading_zero = self.pos - start > 1 && first == b'0';
        let mut rewritten = false;
        while self.bytes.get(self.pos) == Some(&b'!') {
            if val > MAX_FACTORIAL {
                return None;
            }
            val = FACTORIAL_LUT[val as usize];
            self.pos += 1;
            rewritten = true;
        }
        if had_leading_zero && !rewritten && !allow_leading_zero_if_rewritten {
            return None;
        }
        Some((val, had_leading_zero && !rewritten))
    }

    fn parse_primary(&mut self) -> I64Eval {
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let res = match self.parse_expression() {
                    I64Eval::Int(v) => v,
                    other => return other,
                };
                if self.peek() != Some(b')') {
                    return I64Eval::Invalid;
                }
                self.pos += 1;
                I64Eval::Int(res)
            }
            Some(c) if c.is_ascii_digit() => {
                let Some((mut val, mut pending_leading_zero)) = self.parse_digits_and_fact(true)
                else {
                    return I64Eval::Invalid;
                };
                while self.peek() == Some(b'A') {
                    self.pos += 1;
                    let Some((r, _)) = self.parse_digits_and_fact(true) else {
                        return I64Eval::Invalid;
                    };
                    if val > MAX_PERMUTATION || r > MAX_PERMUTATION || r > val {
                        return I64Eval::Invalid;
                    }
                    val = PERM_LUT[val as usize][r as usize];
                    pending_leading_zero = false;
                }
                if pending_leading_zero {
                    return I64Eval::Invalid;
                }
                if val > SAFE_I64_LIMIT {
                    return I64Eval::FallbackF64;
                }
                I64Eval::Int(val as i64)
            }
            _ => I64Eval::Invalid,
        }
    }
}

/// Zero-allocation f64 evaluator for solver expressions with no `[`/`]`
/// (handles `!` and `A` directly in-place).
#[inline]
fn eval_solver_no_floor_f64(expr: &[u8]) -> Option<f64> {
    if expr.is_empty() {
        return None;
    }
    let mut parser = NoWsParser::new(expr);
    let result = parser.parse_expression()?;
    if parser.pos < parser.bytes.len() || result.is_nan() || result.is_infinite() {
        return None;
    }
    Some(result)
}

/// Pre-parsed partial state of a balanced, floor-free prefix expression,
/// enabling O(1) evaluation of `<prefix><op><digit>` completions across all 70
/// `(op, digit)` combinations without re-parsing `<prefix>`.
#[derive(Clone, Copy)]
pub(crate) struct PartialEval {
    /// Whether all intermediates fit cleanly in `i64` (no `/`, no overflow).
    pub is_i64: bool,
    // i64 fields (valid when `is_i64` is true)
    pub sum_before_term_i: i64,
    pub term_sign_i: i64,
    pub term_val_i: i64,
    pub total_i: i64,
    pub term_before_factor_i: i64,
    pub last_factor_op: u8, // 0 = first factor in term, b'*', b'/', b'%'
    pub last_factor_val_i: i64,
    // f64 fields (always valid)
    pub sum_before_term_f: f64,
    pub term_sign_f: f64,
    pub term_val_f: f64,
    pub total_f: f64,
    pub term_before_factor_f: f64,
    pub last_factor_val_f: f64,
    /// True if the last factor was NOT already a `^` chain or unary `-`,
    /// so appending `^ d` combines directly with `last_factor_val`.
    pub can_pow_factor: bool,
    /// True if the last factor was a plain numeric/factorial/permutation token
    /// (not `(...)` and not a `^` chain), so appending `A d` combines directly.
    pub can_perm_factor: bool,
    /// True when the last factor was a single `a ^ b` (`is_i64` with non-negative
    /// integer `a` and `b` where `b` was not itself a `^` chain), enabling O(1)
    /// evaluation of `a ^ (b ^ d)` without re-parsing the prefix string!
    pub has_single_pow: bool,
    pub pow_base_i: i64,
    pub pow_exp_i: i64,
}

impl PartialEval {
    #[inline]
    pub fn apply_add(&self, d: i64) -> Option<i64> {
        if self.is_i64 {
            let v = self.total_i.checked_add(d)?;
            if i64_in_safe_range(v) {
                return Some(v);
            }
        }
        let v = self.total_f + d as f64;
        if is_integer(v) {
            Some(v as i64)
        } else {
            None
        }
    }

    #[inline]
    pub fn apply_sub(&self, d: i64) -> Option<i64> {
        if self.is_i64 {
            let v = self.total_i.checked_sub(d)?;
            if i64_in_safe_range(v) {
                return Some(v);
            }
        }
        let v = self.total_f - d as f64;
        if is_integer(v) {
            Some(v as i64)
        } else {
            None
        }
    }

    #[inline]
    pub fn apply_mul(&self, d: i64) -> Option<i64> {
        if self.is_i64 {
            if let Some(t) = self.term_val_i.checked_mul(d) {
                if i64_in_safe_range(t) {
                    if let Some(v) = self.sum_before_term_i.checked_add(self.term_sign_i * t) {
                        if i64_in_safe_range(v) {
                            return Some(v);
                        }
                    }
                }
            }
        }
        let v = self.sum_before_term_f + self.term_sign_f * (self.term_val_f * d as f64);
        if is_integer(v) {
            Some(v as i64)
        } else {
            None
        }
    }

    #[inline]
    pub fn apply_div(&self, d: i64) -> Option<i64> {
        if d == 0 {
            return None;
        }
        if self.is_i64 {
            if self.term_val_i % d == 0 {
                let t = self.term_val_i / d;
                if let Some(v) = self.sum_before_term_i.checked_add(self.term_sign_i * t) {
                    if i64_in_safe_range(v) {
                        return Some(v);
                    }
                }
            } else if self.sum_before_term_i == 0
                || (self.sum_before_term_i.unsigned_abs() < (1u64 << 32)
                    && d.unsigned_abs() <= 362_880)
                || (self.sum_before_term_i.unsigned_abs() < (1u64 << 45) && d.unsigned_abs() <= 30)
            {
                // Half-ULP of `sum_before_term_i` is strictly smaller than `1/|d|`,
                // so `sum + sign * (term / d)` cannot round to an integer in f64.
                return None;
            }
        }
        let v = self.sum_before_term_f + self.term_sign_f * (self.term_val_f / d as f64);
        if is_integer(v) {
            Some(v as i64)
        } else {
            None
        }
    }

    #[inline]
    pub fn apply_rem(&self, d: i64) -> Option<i64> {
        if d == 0 {
            return None;
        }
        if self.is_i64 {
            let t = self.term_val_i % d;
            if let Some(v) = self.sum_before_term_i.checked_add(self.term_sign_i * t) {
                if i64_in_safe_range(v) {
                    return Some(v);
                }
            }
        }
        let t = fast_rem_f64(self.term_val_f, d as f64);
        let v = self.sum_before_term_f + self.term_sign_f * t;
        if is_integer(v) {
            Some(v as i64)
        } else {
            None
        }
    }

    #[inline]
    fn combine_new_factor_i64(&self, new_factor: i64) -> Option<i64> {
        let new_term = match self.last_factor_op {
            0 => new_factor,
            b'*' => {
                let p = self.term_before_factor_i.checked_mul(new_factor)?;
                if !i64_in_safe_range(p) {
                    return None;
                }
                p
            }
            b'/' => {
                if new_factor == 0 {
                    return None;
                }
                if self.term_before_factor_i % new_factor != 0 {
                    return None;
                }
                self.term_before_factor_i / new_factor
            }
            b'%' => {
                if new_factor == 0 {
                    return None;
                }
                self.term_before_factor_i % new_factor
            }
            _ => return None,
        };
        let v = self
            .sum_before_term_i
            .checked_add(self.term_sign_i * new_term)?;
        if i64_in_safe_range(v) {
            Some(v)
        } else {
            None
        }
    }

    #[inline]
    fn combine_new_factor_f64(&self, new_factor: f64) -> Option<i64> {
        let new_term = match self.last_factor_op {
            0 => new_factor,
            b'*' => self.term_before_factor_f * new_factor,
            b'/' => {
                if new_factor == 0.0 {
                    return None;
                }
                self.term_before_factor_f / new_factor
            }
            b'%' => {
                if new_factor == 0.0 {
                    return None;
                }
                fast_rem_f64(self.term_before_factor_f, new_factor)
            }
            _ => return None,
        };
        let v = self.sum_before_term_f + self.term_sign_f * new_term;
        if is_integer(v) {
            Some(v as i64)
        } else {
            None
        }
    }

    /// Evaluate `<prefix> ^ d` for non-negative integer exponent `d`.
    /// Caller must check `self.can_pow_factor` first.
    #[inline]
    pub fn apply_pow_digit(&self, d: u32) -> Option<i64> {
        debug_assert!(self.can_pow_factor);
        if self.is_i64 {
            let b0 = self.last_factor_val_i;
            if d == 0 {
                if let Some(v) = self.combine_new_factor_i64(1) {
                    return Some(v);
                }
            } else if b0 == 0 {
                if let Some(v) = self.combine_new_factor_i64(0) {
                    return Some(v);
                }
            } else if b0 == 1 {
                if let Some(v) = self.combine_new_factor_i64(1) {
                    return Some(v);
                }
            } else if b0 == -1 {
                if let Some(v) = self.combine_new_factor_i64(if (d & 1) == 0 { 1 } else { -1 }) {
                    return Some(v);
                }
            } else if d >= 1024 || (d >= 720 && b0.unsigned_abs() >= 3) {
                // Always overflows f64 to ±inf (`2^1024 = inf`, `3^720 > 2^1141 = inf`).
                return None;
            } else if d <= 52 {
                let mut acc: i64 = 1;
                let mut b = b0;
                let mut e = d;
                let mut ok = true;
                while e > 0 {
                    if e & 1 != 0 {
                        if let Some(next) = acc.checked_mul(b) {
                            if i64_in_safe_range(next) {
                                acc = next;
                            } else {
                                ok = false;
                                break;
                            }
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    e >>= 1;
                    if e > 0 {
                        if let Some(next_b) = b.checked_mul(b) {
                            if i64_in_safe_range(next_b) {
                                b = next_b;
                            } else {
                                ok = false;
                                break;
                            }
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    if let Some(v) = self.combine_new_factor_i64(acc) {
                        return Some(v);
                    }
                }
            }
        }
        let nf = fast_pow_f64(self.last_factor_val_f, d as f64)?;
        self.combine_new_factor_f64(nf)
    }

    /// Evaluate `<prefix> ^ d` when the last factor is a single `a ^ b`
    /// (`self.has_single_pow`), computing `a ^ (b ^ d)` without re-parsing.
    #[inline]
    pub fn apply_chained_pow_digit(&self, d: u32) -> Option<i64> {
        debug_assert!(self.has_single_pow && self.is_i64);
        let a = self.pow_base_i;
        let b = self.pow_exp_i;
        // Compute `e = b ^ d`.
        let e_opt: Option<u32> = if d == 0 {
            Some(1)
        } else if d == 1 {
            if b >= 0 && b <= u32::MAX as i64 {
                Some(b as u32)
            } else {
                None
            }
        } else if b == 0 {
            Some(0)
        } else if b == 1 {
            Some(1)
        } else if b > 1 {
            let mut acc: u64 = 1;
            let mut base = b as u64;
            let mut rem = d;
            let mut ok = true;
            while rem > 0 {
                if rem & 1 != 0 {
                    acc = acc.saturating_mul(base);
                    if acc >= 1024 {
                        ok = false;
                        break;
                    }
                }
                rem >>= 1;
                if rem > 0 {
                    base = base.saturating_mul(base);
                    if base >= 1024 {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                Some(acc as u32)
            } else {
                // `b ^ d >= 1024`: first verify `b ^ d` itself is finite in f64
                // (e.g. `1 ^ 2 ^ 7!` fails because `2 ^ 5040 = inf`!).
                let ef = fast_pow_f64(b as f64, d as f64)?;
                if a == 0 {
                    return self.combine_new_factor_i64(0);
                } else if a == 1 {
                    return self.combine_new_factor_i64(1);
                } else if a == -1 {
                    let nf = if ef == ef.floor() && ((b & 1) == 0) {
                        1
                    } else {
                        -1
                    };
                    return self.combine_new_factor_i64(nf);
                } else {
                    return None;
                }
            }
        } else {
            // Negative `b`: fall through to general f64.
            let ef = fast_pow_f64(b as f64, d as f64)?;
            let nf = fast_pow_f64(a as f64, ef)?;
            return self.combine_new_factor_f64(nf);
        };

        let Some(e) = e_opt else {
            let ef = fast_pow_f64(b as f64, d as f64)?;
            let nf = fast_pow_f64(a as f64, ef)?;
            return self.combine_new_factor_f64(nf);
        };

        // Now evaluate `a ^ e` (`e < 1024`)!
        if e == 0 {
            return self.combine_new_factor_i64(1);
        }
        if a == 0 {
            return self.combine_new_factor_i64(0);
        }
        if a == 1 {
            return self.combine_new_factor_i64(1);
        }
        if a == -1 {
            return self.combine_new_factor_i64(if (e & 1) == 0 { 1 } else { -1 });
        }
        if e >= 720 && a.unsigned_abs() >= 3 {
            return None;
        }
        if e <= 52 {
            let mut acc: i64 = 1;
            let mut base = a;
            let mut rem = e;
            let mut ok = true;
            while rem > 0 {
                if rem & 1 != 0 {
                    if let Some(next) = acc.checked_mul(base) {
                        if i64_in_safe_range(next) {
                            acc = next;
                        } else {
                            ok = false;
                            break;
                        }
                    } else {
                        ok = false;
                        break;
                    }
                }
                rem >>= 1;
                if rem > 0 {
                    if let Some(next_b) = base.checked_mul(base) {
                        if i64_in_safe_range(next_b) {
                            base = next_b;
                        } else {
                            ok = false;
                            break;
                        }
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if let Some(v) = self.combine_new_factor_i64(acc) {
                    return Some(v);
                }
            }
        }
        let nf = fast_pow_f64(a as f64, e as f64)?;
        self.combine_new_factor_f64(nf)
    }

    /// Evaluate `<prefix> A d` for digit `d` (`0..=9`). Caller must check
    /// `self.can_perm_factor` first.
    #[inline(always)]
    pub fn apply_perm_digit(&self, d: usize) -> Option<i64> {
        debug_assert!(self.can_perm_factor);
        let m = self.last_factor_val_i;
        if m < 0 || m > MAX_PERMUTATION as i64 || d > m as usize {
            return None;
        }
        let nf = PERM_LUT[m as usize][d] as i64;
        if self.is_i64 {
            if let Some(v) = self.combine_new_factor_i64(nf) {
                return Some(v);
            }
        }
        self.combine_new_factor_f64(nf as f64)
    }
}

/// Parse a balanced, floor-free solver prefix into a [`PartialEval`] for fast
/// leaf completion. Returns `None` if the prefix itself is syntactically/domain
/// invalid (e.g. contains `1/0`, `13!`, `2A5`).
pub(crate) fn eval_solver_partial(expr: &[u8]) -> Option<PartialEval> {
    if expr.is_empty() {
        return None;
    }
    let mut has_div = false;
    for &b in expr {
        if b == b'/' {
            has_div = true;
            break;
        }
    }
    if !has_div {
        if let Some(pe) = eval_solver_partial_i64(expr) {
            return Some(pe);
        }
    }
    eval_solver_partial_f64(expr)
}

fn eval_solver_partial_i64(expr: &[u8]) -> Option<PartialEval> {
    let mut p = SolverI64Parser {
        bytes: expr,
        pos: 0,
    };
    let mut sum_before_term: i64 = 0;
    let mut term_sign: i64 = 1;
    let (
        mut term_val,
        mut term_before_factor,
        mut last_factor_op,
        mut last_factor_val,
        mut can_pow,
        mut can_perm,
        mut single_pow,
    ) = parse_term_partial_i64(&mut p)?;
    let mut total = term_val;

    loop {
        match p.peek() {
            Some(b'+') => {
                p.pos += 1;
                sum_before_term = total;
                term_sign = 1;
                let t = parse_term_partial_i64(&mut p)?;
                term_val = t.0;
                term_before_factor = t.1;
                last_factor_op = t.2;
                last_factor_val = t.3;
                can_pow = t.4;
                can_perm = t.5;
                single_pow = t.6;
                total = total.checked_add(term_val)?;
                if !i64_in_safe_range(total) {
                    return None;
                }
            }
            Some(b'-') => {
                p.pos += 1;
                sum_before_term = total;
                term_sign = -1;
                let t = parse_term_partial_i64(&mut p)?;
                term_val = t.0;
                term_before_factor = t.1;
                last_factor_op = t.2;
                last_factor_val = t.3;
                can_pow = t.4;
                can_perm = t.5;
                single_pow = t.6;
                total = total.checked_sub(term_val)?;
                if !i64_in_safe_range(total) {
                    return None;
                }
            }
            _ => break,
        }
    }

    if p.pos < p.bytes.len() {
        return None;
    }

    let (has_single_pow, pow_base_i, pow_exp_i) = match single_pow {
        Some((a, b)) => (true, a, b),
        None => (false, 0, 0),
    };

    Some(PartialEval {
        is_i64: true,
        sum_before_term_i: sum_before_term,
        term_sign_i: term_sign,
        term_val_i: term_val,
        total_i: total,
        term_before_factor_i: term_before_factor,
        last_factor_op,
        last_factor_val_i: last_factor_val,
        sum_before_term_f: sum_before_term as f64,
        term_sign_f: term_sign as f64,
        term_val_f: term_val as f64,
        total_f: total as f64,
        term_before_factor_f: term_before_factor as f64,
        last_factor_val_f: last_factor_val as f64,
        can_pow_factor: can_pow,
        can_perm_factor: can_perm,
        has_single_pow,
        pow_base_i,
        pow_exp_i,
    })
}

type PowerPartialI64 = (i64, bool, bool, Option<(i64, i64)>);
type TermPartialI64 = (i64, i64, u8, i64, bool, bool, Option<(i64, i64)>);

#[inline]
fn parse_power_partial_i64(p: &mut SolverI64Parser<'_>) -> Option<PowerPartialI64> {
    let start_ch = p.peek()?;
    let starts_with_digit = start_ch.is_ascii_digit();
    let val = match p.parse_unary() {
        I64Eval::Int(v) => v,
        _ => return None,
    };
    if p.peek() == Some(b'^') {
        p.pos += 1;
        // Check whether the exponent itself is a plain unary (single `a ^ b`)
        // vs a nested `^` chain (`a ^ b ^ c`).
        let exp_start_ch = p.peek()?;
        let exp_val = match p.parse_unary() {
            I64Eval::Int(v) => v,
            _ => return None,
        };
        let (exp, is_single) = if p.peek() == Some(b'^') {
            p.pos += 1;
            let rhs_exp = match p.parse_power() {
                I64Eval::Int(v) => v,
                _ => return None,
            };
            if !(0..=52).contains(&rhs_exp) {
                return None;
            }
            let mut e = rhs_exp as u32;
            let mut b = exp_val;
            let mut acc: i64 = 1;
            while e > 0 {
                if e & 1 != 0 {
                    acc = acc.checked_mul(b)?;
                    if !i64_in_safe_range(acc) {
                        return None;
                    }
                }
                e >>= 1;
                if e > 0 {
                    b = b.checked_mul(b)?;
                    if !i64_in_safe_range(b) {
                        return None;
                    }
                }
            }
            (acc, false)
        } else {
            (exp_val, exp_start_ch != b'-')
        };
        if !(0..=52).contains(&exp) {
            return None;
        }
        let mut e = exp as u32;
        let mut b = val;
        let mut acc: i64 = 1;
        while e > 0 {
            if e & 1 != 0 {
                acc = acc.checked_mul(b)?;
                if !i64_in_safe_range(acc) {
                    return None;
                }
            }
            e >>= 1;
            if e > 0 {
                b = b.checked_mul(b)?;
                if !i64_in_safe_range(b) {
                    return None;
                }
            }
        }
        let single_pow = if is_single { Some((val, exp)) } else { None };
        Some((acc, false, false, single_pow))
    } else {
        Some((val, start_ch != b'-', starts_with_digit, None))
    }
}

#[inline]
fn parse_term_partial_i64(p: &mut SolverI64Parser<'_>) -> Option<TermPartialI64> {
    let (mut result, mut can_pow, mut can_perm, mut single_pow) = parse_power_partial_i64(p)?;
    let mut term_before_factor: i64 = 0;
    let mut last_op: u8 = 0;
    let mut last_factor = result;

    loop {
        match p.peek() {
            Some(b'*') => {
                p.pos += 1;
                if p.peek() == Some(b'*') {
                    return None;
                }
                term_before_factor = result;
                last_op = b'*';
                let (rhs, cp, cperm, sp) = parse_power_partial_i64(p)?;
                last_factor = rhs;
                can_pow = cp;
                can_perm = cperm;
                single_pow = sp;
                result = result.checked_mul(rhs)?;
                if !i64_in_safe_range(result) {
                    return None;
                }
            }
            Some(b'%') => {
                p.pos += 1;
                term_before_factor = result;
                last_op = b'%';
                let (rhs, cp, cperm, sp) = parse_power_partial_i64(p)?;
                if rhs == 0 {
                    return None;
                }
                last_factor = rhs;
                can_pow = cp;
                can_perm = cperm;
                single_pow = sp;
                result %= rhs;
            }
            _ => break,
        }
    }
    Some((
        result,
        term_before_factor,
        last_op,
        last_factor,
        can_pow,
        can_perm,
        single_pow,
    ))
}

fn eval_solver_partial_f64(expr: &[u8]) -> Option<PartialEval> {
    let mut p = NoWsParser::new(expr);
    let mut sum_before_term = 0.0f64;
    let mut term_sign = 1.0f64;
    let (
        mut term_val,
        mut term_before_factor,
        mut last_factor_op,
        mut last_factor_val,
        mut can_pow,
        mut can_perm,
    ) = parse_term_partial_f64(&mut p)?;
    let mut total = term_val;

    loop {
        match p.peek() {
            Some(b'+') => {
                p.advance();
                sum_before_term = total;
                term_sign = 1.0;
                let t = parse_term_partial_f64(&mut p)?;
                term_val = t.0;
                term_before_factor = t.1;
                last_factor_op = t.2;
                last_factor_val = t.3;
                can_pow = t.4;
                can_perm = t.5;
                total += term_val;
            }
            Some(b'-') => {
                p.advance();
                sum_before_term = total;
                term_sign = -1.0;
                let t = parse_term_partial_f64(&mut p)?;
                term_val = t.0;
                term_before_factor = t.1;
                last_factor_op = t.2;
                last_factor_val = t.3;
                can_pow = t.4;
                can_perm = t.5;
                total -= term_val;
            }
            _ => break,
        }
    }

    if p.pos < p.bytes.len() || total.is_nan() || total.is_infinite() {
        return None;
    }

    let is_safe_int = |x: f64| is_integer(x) && x.abs() <= (SAFE_I64_LIMIT as f64);
    let can_promote_i64 = is_safe_int(sum_before_term)
        && is_safe_int(term_val)
        && is_safe_int(total)
        && is_safe_int(term_before_factor)
        && is_safe_int(last_factor_val);

    if can_promote_i64 {
        let last_factor_val_i = last_factor_val as i64;
        return Some(PartialEval {
            is_i64: true,
            sum_before_term_i: sum_before_term as i64,
            term_sign_i: term_sign as i64,
            term_val_i: term_val as i64,
            total_i: total as i64,
            term_before_factor_i: term_before_factor as i64,
            last_factor_op,
            last_factor_val_i,
            sum_before_term_f: sum_before_term,
            term_sign_f: term_sign,
            term_val_f: term_val,
            total_f: total,
            term_before_factor_f: term_before_factor,
            last_factor_val_f: last_factor_val,
            can_pow_factor: can_pow,
            can_perm_factor: can_perm && (0..=MAX_PERMUTATION as i64).contains(&last_factor_val_i),
            has_single_pow: false,
            pow_base_i: 0,
            pow_exp_i: 0,
        });
    }

    let last_factor_val_i = if can_perm
        && is_integer(last_factor_val)
        && last_factor_val >= 0.0
        && last_factor_val <= MAX_PERMUTATION as f64
    {
        last_factor_val as i64
    } else {
        -1
    };

    Some(PartialEval {
        is_i64: false,
        sum_before_term_i: 0,
        term_sign_i: 0,
        term_val_i: 0,
        total_i: 0,
        term_before_factor_i: 0,
        last_factor_op,
        last_factor_val_i,
        sum_before_term_f: sum_before_term,
        term_sign_f: term_sign,
        term_val_f: term_val,
        total_f: total,
        term_before_factor_f: term_before_factor,
        last_factor_val_f: last_factor_val,
        can_pow_factor: can_pow,
        can_perm_factor: can_perm && last_factor_val_i >= 0,
        has_single_pow: false,
        pow_base_i: 0,
        pow_exp_i: 0,
    })
}

#[inline]
fn parse_power_partial_f64(p: &mut NoWsParser<'_>) -> Option<(f64, bool, bool)> {
    let start_ch = p.peek()?;
    let starts_with_digit = start_ch.is_ascii_digit();
    let base = p.parse_unary()?;
    if p.peek() == Some(b'^') {
        p.advance();
        let exp = p.parse_power()?;
        let val = fast_pow_f64(base, exp)?;
        Some((val, false, false))
    } else {
        Some((base, start_ch != b'-', starts_with_digit))
    }
}

#[inline]
fn parse_term_partial_f64(p: &mut NoWsParser<'_>) -> Option<(f64, f64, u8, f64, bool, bool)> {
    let (mut result, mut can_pow, mut can_perm) = parse_power_partial_f64(p)?;
    let mut term_before_factor = 0.0f64;
    let mut last_op: u8 = 0;
    let mut last_factor = result;

    loop {
        match p.peek() {
            Some(b'*') => {
                p.advance();
                if p.peek() == Some(b'*') {
                    return None;
                }
                term_before_factor = result;
                last_op = b'*';
                let (rhs, cp, cperm) = parse_power_partial_f64(p)?;
                last_factor = rhs;
                can_pow = cp;
                can_perm = cperm;
                result *= rhs;
            }
            Some(b'/') => {
                p.advance();
                term_before_factor = result;
                last_op = b'/';
                let (rhs, cp, cperm) = parse_power_partial_f64(p)?;
                if rhs == 0.0 {
                    return None;
                }
                last_factor = rhs;
                can_pow = cp;
                can_perm = cperm;
                result /= rhs;
            }
            Some(b'%') => {
                p.advance();
                term_before_factor = result;
                last_op = b'%';
                let (rhs, cp, cperm) = parse_power_partial_f64(p)?;
                if rhs == 0.0 {
                    return None;
                }
                last_factor = rhs;
                can_pow = cp;
                can_perm = cperm;
                result = fast_rem_f64(result, rhs);
            }
            _ => break,
        }
    }
    Some((
        result,
        term_before_factor,
        last_op,
        last_factor,
        can_pow,
        can_perm,
    ))
}

fn resolve_floor_brackets_bytes(expr: &[u8]) -> Option<Vec<u8>> {
    let mut processed = expr.to_vec();
    let mut bracket_iterations = 0;
    const MAX_BRACKET_ITERATIONS: usize = 10;

    while bracket_iterations < MAX_BRACKET_ITERATIONS {
        if let Some(start) = processed.iter().rposition(|&b| b == b'[') {
            let end_rel = processed[start + 1..].iter().position(|&b| b == b']')?;
            let inner_start = start + 1;
            let inner_end = start + 1 + end_rel;
            let inner_expr = &processed[inner_start..inner_end];

            if inner_expr.is_empty() {
                return None;
            }

            let inner_val = evaluate_inner_expression_bytes(inner_expr)?;
            if !inner_val.is_finite() {
                return None;
            }

            let floored = inner_val.floor() as i64;
            let mut next = Vec::with_capacity(processed.len() + 16);
            next.extend_from_slice(&processed[..start]);
            append_i64_decimal(&mut next, floored);
            next.extend_from_slice(&processed[inner_end + 1..]);
            processed = next;
        } else {
            break;
        }
        bracket_iterations += 1;
    }

    if bracket_iterations >= MAX_BRACKET_ITERATIONS && processed.contains(&b'[') {
        return None;
    }

    Some(processed)
}

/// Evaluate an expression inside floor brackets (no nested brackets expected)
#[inline]
fn evaluate_inner_expression_bytes(expr: &[u8]) -> Option<f64> {
    if expr.is_empty() {
        return None;
    }

    let mut has_factorial = false;
    let mut has_permutation = false;
    for &b in expr {
        match b {
            b'!' => has_factorial = true,
            b'A' => has_permutation = true,
            _ => {}
        }
    }

    if !has_factorial && !has_permutation {
        return evaluate_arithmetic_bytes(expr);
    }

    let mut current: Cow<'_, [u8]> = Cow::Borrowed(expr);

    if has_factorial {
        current = Cow::Owned(handle_factorials_bytes(current.as_ref())?);
    }

    if has_permutation {
        current = Cow::Owned(handle_permutations_bytes(current.as_ref())?);
    }

    evaluate_arithmetic_bytes(current.as_ref())
}

/// Handle factorial expressions in the byte string
fn handle_factorials_bytes(expr: &[u8]) -> Option<Vec<u8>> {
    let mut result: Vec<u8> = Vec::with_capacity(expr.len() + 8);
    let mut i = 0;

    while i < expr.len() {
        let ch = expr[i];
        if ch == b'!' {
            if result.is_empty() {
                return None;
            }

            let mut j = result.len();
            while j > 0 && result[j - 1].is_ascii_digit() {
                j -= 1;
            }

            if j == result.len() {
                return None;
            }

            let n = parse_u64_digits(&result[j..])?;
            if n > MAX_FACTORIAL {
                return None;
            }

            let factorial = compute_factorial(n);
            result.truncate(j);
            append_u64_decimal(&mut result, factorial);
        } else {
            result.push(ch);
        }
        i += 1;
    }

    Some(result)
}

/// Compute factorial
#[inline]
fn compute_factorial(n: u64) -> u64 {
    FACTORIAL_LUT[n as usize]
}

/// Handle permutation expressions (nAr = n!/(n-r)!)
fn handle_permutations_bytes(expr: &[u8]) -> Option<Vec<u8>> {
    let mut result: Vec<u8> = Vec::with_capacity(expr.len() + 8);
    let mut i = 0;

    while i < expr.len() {
        let ch = expr[i];
        if ch == b'A' {
            if result.is_empty() {
                return None;
            }

            let mut j = result.len();
            while j > 0 && result[j - 1].is_ascii_digit() {
                j -= 1;
            }

            if j == result.len() {
                return None;
            }

            let m = parse_u64_digits(&result[j..])?;

            let mut k = i + 1;
            while k < expr.len() && expr[k].is_ascii_digit() {
                k += 1;
            }

            if k == i + 1 {
                return None;
            }

            let n = parse_u64_digits(&expr[i + 1..k])?;
            if m > MAX_PERMUTATION || n > MAX_PERMUTATION || n > m {
                return None;
            }

            let perm = compute_permutation(m, n);
            result.truncate(j);
            append_u64_decimal(&mut result, perm);
            i = k;
            continue;
        } else {
            result.push(ch);
        }
        i += 1;
    }

    Some(result)
}

/// Compute permutation P(m,n) = m!/(m-n)!
#[inline]
fn compute_permutation(m: u64, n: u64) -> u64 {
    PERM_LUT[m as usize][n as usize]
}

#[inline]
fn parse_u64_digits(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(value)
}

#[inline]
fn append_u64_decimal(buf: &mut Vec<u8>, mut n: u64) {
    if n == 0 {
        buf.push(b'0');
        return;
    }

    let mut tmp = [0u8; 20];
    let mut idx = tmp.len();
    while n > 0 {
        idx -= 1;
        tmp[idx] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    buf.extend_from_slice(&tmp[idx..]);
}

#[inline]
fn append_i64_decimal(buf: &mut Vec<u8>, n: i64) {
    if n < 0 {
        buf.push(b'-');
        // `unsigned_abs` instead of `-n`: negating i64::MIN overflows and panics
        // in debug builds, and this path is reachable from public evaluator input.
        append_u64_decimal(buf, n.unsigned_abs());
    } else {
        append_u64_decimal(buf, n as u64);
    }
}

/// Evaluate a simple arithmetic expression using a recursive descent parser.
/// Supports: +, -, *, /, %, ^, parentheses
fn evaluate_arithmetic_bytes(expr: &[u8]) -> Option<f64> {
    if expr.is_empty() {
        return None;
    }

    let mut parser = Parser::new(expr);
    let result = parser.parse_expression()?;
    parser.skip_whitespace();

    if parser.pos < parser.bytes.len() || result.is_nan() || result.is_infinite() {
        return None;
    }

    Some(result)
}

/// Recursive descent parser for arithmetic expressions
struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    #[inline]
    fn new(expr: &'a [u8]) -> Self {
        Self {
            bytes: expr,
            pos: 0,
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn advance(&mut self) -> Option<u8> {
        let ch = self.bytes.get(self.pos).copied();
        if ch.is_some() {
            self.pos += 1;
        }
        ch
    }

    #[inline]
    fn skip_whitespace(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_expression(&mut self) -> Option<f64> {
        let mut result = self.parse_term()?;

        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'+') => {
                    self.advance();
                    result += self.parse_term()?;
                }
                Some(b'-') => {
                    self.advance();
                    result -= self.parse_term()?;
                }
                _ => break,
            }
        }

        Some(result)
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut result = self.parse_power()?;

        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'*') => {
                    self.advance();
                    if self.peek() == Some(b'*') {
                        return None;
                    }
                    result *= self.parse_power()?;
                }
                Some(b'/') => {
                    self.advance();
                    let right = self.parse_power()?;
                    if right == 0.0 {
                        return None;
                    }
                    result /= right;
                }
                Some(b'%') => {
                    self.advance();
                    let right = self.parse_power()?;
                    if right == 0.0 {
                        return None;
                    }
                    result %= right;
                }
                _ => break,
            }
        }

        Some(result)
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_unary()?;

        self.skip_whitespace();
        if self.peek() == Some(b'^') {
            self.advance();
            let exp = self.parse_power()?;
            if base < 0.0 && exp != exp.floor() {
                return None;
            }
            let result = base.powf(exp);
            if result.is_nan() || result.is_infinite() {
                return None;
            }
            Some(result)
        } else {
            Some(base)
        }
    }

    fn parse_unary(&mut self) -> Option<f64> {
        self.skip_whitespace();
        if self.peek() == Some(b'-') {
            self.advance();
            Some(-self.parse_unary()?)
        } else {
            self.parse_primary()
        }
    }

    fn parse_primary(&mut self) -> Option<f64> {
        self.skip_whitespace();

        match self.peek() {
            Some(b'(') => {
                self.advance();
                let result = self.parse_expression()?;
                self.skip_whitespace();
                if self.peek() != Some(b')') {
                    return None;
                }
                self.advance();
                Some(result)
            }
            Some(c) if c.is_ascii_digit() => {
                let start = self.pos;
                let mut value = 0.0f64;
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() {
                        value = value * 10.0 + (c - b'0') as f64;
                        self.advance();
                    } else {
                        break;
                    }
                }
                if self.pos - start > 1 && self.bytes[start] == b'0' {
                    return None;
                }
                Some(value)
            }
            _ => None,
        }
    }
}

struct NoWsParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> NoWsParser<'a> {
    #[inline]
    fn new(expr: &'a [u8]) -> Self {
        Self {
            bytes: expr,
            pos: 0,
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn advance(&mut self) {
        self.pos += 1;
    }

    fn parse_expression(&mut self) -> Option<f64> {
        let mut result = self.parse_term()?;
        loop {
            match self.peek() {
                Some(b'+') => {
                    self.advance();
                    result += self.parse_term()?;
                }
                Some(b'-') => {
                    self.advance();
                    result -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Some(result)
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut result = self.parse_power()?;
        loop {
            match self.peek() {
                Some(b'*') => {
                    self.advance();
                    if self.peek() == Some(b'*') {
                        return None;
                    }
                    result *= self.parse_power()?;
                }
                Some(b'/') => {
                    self.advance();
                    let right = self.parse_power()?;
                    if right == 0.0 {
                        return None;
                    }
                    result /= right;
                }
                Some(b'%') => {
                    self.advance();
                    let right = self.parse_power()?;
                    if right == 0.0 {
                        return None;
                    }
                    result = fast_rem_f64(result, right);
                }
                _ => break,
            }
        }
        Some(result)
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_unary()?;
        if self.peek() == Some(b'^') {
            self.advance();
            let exp = self.parse_power()?;
            fast_pow_f64(base, exp)
        } else {
            Some(base)
        }
    }

    fn parse_unary(&mut self) -> Option<f64> {
        if self.peek() == Some(b'-') {
            self.advance();
            Some(-self.parse_unary()?)
        } else {
            self.parse_primary()
        }
    }

    #[inline]
    fn parse_digits_and_fact_f64(&mut self) -> Option<(f64, u64, bool, bool)> {
        let start = self.pos;
        let first = *self.bytes.get(start)?;
        if !first.is_ascii_digit() {
            return None;
        }
        let mut uval: Option<u64> = Some((first - b'0') as u64);
        let mut fval = (first - b'0') as f64;
        self.pos += 1;
        while let Some(&c) = self.bytes.get(self.pos) {
            if c.is_ascii_digit() {
                let d = (c - b'0') as u64;
                uval = uval.and_then(|v| v.checked_mul(10)?.checked_add(d));
                fval = fval * 10.0 + d as f64;
                self.pos += 1;
            } else {
                break;
            }
        }
        let had_leading_zero = self.pos - start > 1 && first == b'0';
        let mut rewritten = false;
        while self.bytes.get(self.pos) == Some(&b'!') {
            let v = uval?;
            if v > MAX_FACTORIAL {
                return None;
            }
            let f = FACTORIAL_LUT[v as usize];
            uval = Some(f);
            fval = f as f64;
            self.pos += 1;
            rewritten = true;
        }
        Some((
            fval,
            uval.unwrap_or(u64::MAX),
            had_leading_zero && !rewritten,
            uval.is_some(),
        ))
    }

    fn parse_primary(&mut self) -> Option<f64> {
        match self.peek() {
            Some(b'(') => {
                self.advance();
                let result = self.parse_expression()?;
                if self.peek() != Some(b')') {
                    return None;
                }
                self.advance();
                Some(result)
            }
            Some(c) if c.is_ascii_digit() => {
                let (mut fval, mut uval, mut pending_lz, mut has_uval) =
                    self.parse_digits_and_fact_f64()?;
                while self.peek() == Some(b'A') {
                    self.advance();
                    let (_, r, _, r_ok) = self.parse_digits_and_fact_f64()?;
                    if !has_uval
                        || !r_ok
                        || uval > MAX_PERMUTATION
                        || r > MAX_PERMUTATION
                        || r > uval
                    {
                        return None;
                    }
                    uval = PERM_LUT[uval as usize][r as usize];
                    fval = uval as f64;
                    has_uval = true;
                    pending_lz = false;
                }
                if pending_lz {
                    return None;
                }
                Some(fval)
            }
            _ => None,
        }
    }
}

/// Check if a value is an integer (matches JS Number.isInteger)
pub fn is_integer(value: f64) -> bool {
    value.is_finite() && value == value.floor()
}

#[inline]
fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

#[inline]
fn is_simple_number_or_negative_bytes(expr: &[u8]) -> bool {
    let trimmed = trim_ascii_whitespace(expr);
    if let Some(stripped) = trimmed.strip_prefix(b"-") {
        !stripped.is_empty() && stripped.iter().all(|b| b.is_ascii_digit())
    } else {
        !trimmed.is_empty() && trimmed.iter().all(|b| b.is_ascii_digit())
    }
}

#[inline]
fn parse_simple_number_or_negative_value_bytes(expr: &[u8]) -> Option<f64> {
    let trimmed = trim_ascii_whitespace(expr);
    let (negative, digits) = if let Some(stripped) = trimmed.strip_prefix(b"-") {
        (true, stripped)
    } else {
        (false, trimmed)
    };

    if digits.is_empty() || !digits.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if digits.len() > 1 && digits[0] == b'0' {
        return None;
    }

    let mut value = 0.0f64;
    for &b in digits {
        value = value * 10.0 + (b - b'0') as f64;
    }

    Some(if negative { -value } else { value })
}

/// Check if a string is a simple number (or negative number)
pub fn is_simple_number_or_negative(expr: &str) -> bool {
    is_simple_number_or_negative_bytes(expr.as_bytes())
}

#[inline]
fn is_valid_equation_bytes_impl(expression: &[u8], check_brackets: bool) -> bool {
    if check_brackets && !check_brackets_bytes(expression) {
        return false;
    }

    let mut main_op: Option<MainOperator> = None;
    let mut main_op_end_index: usize = 0;
    let mut depth: i32 = 0;

    let mut i = 0;
    while i < expression.len() {
        let ch = expression[i];
        if is_open_bracket_b(ch) {
            depth += 1;
        } else if is_close_bracket_b(ch) {
            depth -= 1;
        } else if depth == 0 && is_main_operator_b(ch) {
            match main_op {
                None => {
                    main_op = Some(if ch == b'=' {
                        MainOperator::Equal
                    } else {
                        MainOperator::Greater
                    });
                    main_op_end_index = i + 1;
                }
                Some(MainOperator::Greater) if ch == b'=' => {
                    main_op = Some(MainOperator::GreaterEqual);
                    main_op_end_index = i + 1;
                }
                Some(MainOperator::Equal) if ch == b'=' => return false,
                Some(MainOperator::Equal) => return false,
                Some(MainOperator::GreaterEqual) => return false,
                Some(MainOperator::Greater) => {
                    // Preserve prior behavior for repeated '>' by letting RHS parsing reject it.
                }
            }
        }
        i += 1;
    }

    let Some(main_op) = main_op else {
        return false;
    };

    if main_op_end_index == 0 || main_op_end_index >= expression.len() {
        return false;
    }

    let left_end = if main_op == MainOperator::GreaterEqual {
        main_op_end_index - 2
    } else {
        main_op_end_index - 1
    };

    let left_side = &expression[..left_end];
    let right_side = &expression[main_op_end_index..];

    if left_side.is_empty() || right_side.is_empty() || trim_ascii_whitespace(right_side) == b"-" {
        return false;
    }

    match main_op {
        MainOperator::Equal => {
            let Some(rv) = parse_simple_number_or_negative_value_bytes(right_side) else {
                return false;
            };
            let Some(lv) = evaluate_expression_bytes(left_side) else {
                return false;
            };
            // `is_integer(rv)` rejects a non-finite RHS: a very long numeric
            // literal parses to ±∞, whose `as i64` cast saturates to
            // i64::MAX/MIN and could spuriously equal a saturated LHS.
            is_integer(lv) && is_integer(rv) && (lv as i64) == (rv as i64)
        }
        MainOperator::Greater | MainOperator::GreaterEqual => {
            let left_value = evaluate_expression_bytes(left_side);
            let right_value = evaluate_expression_bytes(right_side);
            match (left_value, right_value) {
                (Some(lv), Some(rv)) if is_integer(lv) && is_integer(rv) => match main_op {
                    MainOperator::Greater => (lv as i64) > (rv as i64),
                    MainOperator::GreaterEqual => (lv as i64) >= (rv as i64),
                    MainOperator::Equal => unreachable!(),
                },
                _ => false,
            }
        }
    }
}

#[inline]
pub(crate) fn is_valid_equation_bytes(expression: &[u8]) -> bool {
    is_valid_equation_bytes_impl(expression, true)
}

/// Validate a complete equation expression
pub fn is_valid_equation(expression: &str) -> bool {
    is_valid_equation_bytes(expression.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_brackets() {
        assert!(check_brackets("1+2"));
        assert!(check_brackets("(1+2)"));
        assert!(check_brackets("[7/2]"));
        assert!(check_brackets("[(1+2)/3]"));
        assert!(!check_brackets("(1+2"));
        assert!(!check_brackets("1+2)"));
        assert!(!check_brackets("[1+2)"));
    }

    #[test]
    fn test_evaluate_simple() {
        assert_eq!(evaluate_expression("1+2"), Some(3.0));
        assert_eq!(evaluate_expression("3*4"), Some(12.0));
        assert_eq!(evaluate_expression("10/2"), Some(5.0));
        assert_eq!(evaluate_expression("2^3"), Some(8.0));
        assert_eq!(evaluate_expression("5%3"), Some(2.0));
    }

    #[test]
    fn test_evaluate_factorial() {
        assert_eq!(evaluate_expression("5!"), Some(120.0));
        assert_eq!(evaluate_expression("0!"), Some(1.0));
        assert_eq!(evaluate_expression("12!"), Some(479001600.0));
        assert_eq!(evaluate_expression("13!"), None); // Too large
    }

    #[test]
    fn test_evaluate_permutation() {
        assert_eq!(evaluate_expression("5A3"), Some(60.0)); // 5*4*3
        assert_eq!(evaluate_expression("10A2"), Some(90.0)); // 10*9
    }

    #[test]
    fn test_evaluate_floor() {
        assert_eq!(evaluate_expression("[7/2]"), Some(3.0));
        assert_eq!(evaluate_expression("[5]"), Some(5.0));
    }

    #[test]
    fn test_is_valid_equation() {
        assert!(is_valid_equation("1+2=3"));
        assert!(is_valid_equation("2*3=6"));
        assert!(is_valid_equation("3>2"));
        assert!(!is_valid_equation("1+2")); // No main operator
        assert!(!is_valid_equation("=3")); // No LHS
    }

    #[test]
    fn test_leading_zero() {
        assert_eq!(evaluate_expression("01"), None);
        assert_eq!(evaluate_expression("0"), Some(0.0));
        assert_eq!(evaluate_expression("10"), Some(10.0));
    }

    #[test]
    fn test_complex_expression() {
        assert!(is_valid_equation("1+2*3=7"));
        assert!(is_valid_equation("2^3=8"));
        assert!(is_valid_equation("5!-1=119"));
        assert!(is_valid_equation("[7/2]*2=6"));
    }

    #[test]
    fn test_rhs_must_be_simple() {
        // RHS of = must be a simple number
        assert!(!is_valid_equation("6=2*3")); // RHS is not a simple number
        assert!(is_valid_equation("2*3=6")); // RHS is simple
        assert!(is_valid_equation("5-8=-3")); // RHS is a negative simple number
    }

    #[test]
    fn test_ge_operator() {
        assert!(is_valid_equation("5>=3"));
        assert!(is_valid_equation("3>=3"));
        assert!(!is_valid_equation("2>=3"));
    }

    #[test]
    fn test_integer_check() {
        assert!(is_integer(5.0));
        assert!(is_integer(-3.0));
        assert!(is_integer(0.0));
        assert!(!is_integer(3.5));
        assert!(!is_integer(f64::NAN));
        assert!(!is_integer(f64::INFINITY));
    }

    #[test]
    fn test_is_simple_number() {
        assert!(is_simple_number_or_negative("5"));
        assert!(is_simple_number_or_negative("-3"));
        assert!(is_simple_number_or_negative("100"));
        assert!(!is_simple_number_or_negative("2*3"));
        assert!(!is_simple_number_or_negative("(5)"));
    }

    #[test]
    fn test_division_results() {
        // 7/2 = 3.5 (not integer)
        assert_eq!(evaluate_expression("7/2"), Some(3.5));
        // [7/2] = 3 (integer via floor)
        assert_eq!(evaluate_expression("[7/2]"), Some(3.0));
    }

    #[test]
    fn test_unary_minus() {
        assert_eq!(evaluate_expression("-5"), Some(-5.0));
        assert_eq!(evaluate_expression("3--2"), Some(5.0));
    }
}
