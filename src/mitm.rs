//! Meet-in-the-middle engine for unconstrained Top-N and Streaming solves,
//! plus a lock-free pooled background writer for streaming output.

use crate::evaluator::{eval_solver_partial, evaluate_solver_int_known, is_integer, FACTORIAL_LUT};
use crate::parallel::{Progress, PHASE_DONE, PHASE_SCORING, PHASE_SEARCHING};
use crate::solver::{idx_of, write_i64_decimal, CountSink, TopNSink, CHARSET_LEN};
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;

/// Maximum small-table expression length stored in memory.
/// `half <= 5` covers every puzzle up to `L = 12` (57.9B solutions) in < 2 MB.
pub(crate) const MAX_MITM_HALF: usize = 5;

/// Small-value direct lookup table bounds (`[-64, 256]`) covering >95% of
/// expression values in O(1) without binary search.
const LUT_MIN: i64 = -64;
const LUT_MAX: i64 = 256;
const LUT_LEN: usize = (LUT_MAX - LUT_MIN + 1) as usize;

// Bit positions matching `solver::CHAR_INDEX`.
const BIT_MINUS: u32 = 1u32 << 11;
const BIT_EQ: u32 = 1u32 << 16;
const BIT_CLOSE_PAREN: u32 = 1u32 << 18;
const BIT_OPEN_FLOOR: u32 = 1u32 << 20;
const BIT_GT: u32 = 1u32 << 22;

const BIT_ADD: u32 = 1u32 << 10;
const BIT_SUB: u32 = 1u32 << 11;
const BIT_MUL: u32 = 1u32 << 12;
const BIT_DIV: u32 = 1u32 << 13;
const BIT_REM: u32 = 1u32 << 14;
const BIT_POW: u32 = 1u32 << 15;
const BIT_FACT: u32 = 1u32 << 19;
const BIT_PERM: u32 = 1u32 << 23;

/// Conservative floating-point safety margin for branch-and-bound pruning.
pub(crate) const SCORE_EPS: f64 = 1e-7;

/// Precomputed `(hi_digit, lo_digit, mask)` for two-digit operands `10..=30`.
const TWO_DIGIT_INFO: [(u8, u8, u32); 21] = {
    let mut arr = [(0u8, 0u8, 0u32); 21];
    let mut i = 0usize;
    while i < 21 {
        let n = 10 + i;
        let hi = (n / 10) as u8;
        let lo = (n % 10) as u8;
        arr[i] = (b'0' + hi, b'0' + lo, (1u32 << hi) | (1u32 << lo));
        i += 1;
    }
    arr
};

/// For `ext` in `10..=30` (21 numbers): digit occurrence counts `hit[d]` are
/// `[3, 11, 11, 3, 2, 2, 2, 2, 2, 2]`.
/// When all 21 values >= 10 (pairing with R in 0..=9, baseline +21 via `r1_hits[10]`):
/// - missing digit `d` gets `9 * hit[d]` = `[27, 99, 99, 27, 18, 18, 18, 18, 18, 18]`.
/// - present digit `d` gets `189` (`189 - 9*hit[d]` delta on top of missing baseline!).
const TWO_DIGIT_GE10_BASE: [u64; 10] = [27, 99, 99, 27, 18, 18, 18, 18, 18, 18];
const TWO_DIGIT_GE10_PRESENT_DELTA: [u64; 10] = [162, 90, 90, 162, 171, 171, 171, 171, 171, 171];
/// When all 21 values <= -1 (pairing with L in 1..=9, baseline +21 on 1..=9 via `l1_hits[9]`):
/// - missing digit `0` gets `9 * 3 = 27`, present digit `0` gets `189` (delta `162`).
/// - missing digit `d in 1..=9` gets `8 * hit[d]` = `[_, 88, 88, 24, 16, 16, 16, 16, 16, 16]`.
/// - present digit `d in 1..=9` gets `168` (`168 - 8*hit[d]` delta on top of missing baseline!).
const TWO_DIGIT_LE_NEG1_BASE: [u64; 10] = [27, 88, 88, 24, 16, 16, 16, 16, 16, 16];
const TWO_DIGIT_LE_NEG1_PRESENT_DELTA: [u64; 10] = [162, 80, 80, 144, 152, 152, 152, 152, 152, 152];

/// Pre-packed `{"solution":"d>` (`15` bytes) for `d in 1..=9` (streaming `s == 1`).
const LHS_1_P0: [u128; 9] = {
    let mut arr = [0u128; 9];
    let mut i = 0usize;
    while i < 9 {
        let mut tmp = [0u8; 16];
        let src = b"{\"solution\":\"";
        let mut k = 0;
        while k < 13 {
            tmp[k] = src[k];
            k += 1;
        }
        tmp[13] = b'1' + i as u8;
        tmp[14] = b'>';
        arr[i] = u128::from_ne_bytes(tmp);
        i += 1;
    }
    arr
};

/// Pre-packed `d"}\n` (`4` bytes) for `d in 0..=9` (streaming `s == 1`).
const RHS_1_PACKED: [u64; 10] = {
    let mut arr = [0u64; 10];
    let mut i = 0usize;
    while i < 10 {
        let mut tmp = [0u8; 8];
        tmp[0] = b'0' + i as u8;
        tmp[1] = b'"';
        tmp[2] = b'}';
        tmp[3] = b'\n';
        arr[i] = u64::from_ne_bytes(tmp);
        i += 1;
    }
    arr
};

// ===========================================================================
// Exact Syntactic RHS Count DP
// ===========================================================================

/// Exact number of syntactically valid RHS expressions of length `r` (starting
/// immediately after `'>'`) that reach `index == length` in the baseline
/// solver's `recursive_search` when unconstrained.
pub(crate) fn syntactic_rhs_count(r: usize) -> u64 {
    if r == 0 {
        return 0;
    }
    const NUM_STATES: usize = 16;
    let max_pd = r / 2 + 1;
    let stride = max_pd + 1;
    let mut cur = vec![0u64; NUM_STATES * stride];
    let mut next = vec![0u64; NUM_STATES * stride];
    cur[0] = 1;

    for _step in 0..r {
        next.fill(0);
        for st in 0..NUM_STATES {
            let base = st * stride;
            for pd in 0..=max_pd {
                let c = cur[base + pd];
                if c == 0 {
                    continue;
                }
                match st {
                    0 | 4 => {
                        next[stride + pd] += c * 2;
                        next[2 * stride + pd] += c;
                        next[3 * stride + pd] += c * 7;
                        if pd < max_pd {
                            next[4 * stride + (pd + 1)] += c;
                        }
                        next[8 * stride + pd] += c;
                    }
                    1 => {
                        next[3 * stride + pd] += c * 10;
                        next[4 * stride + pd] += c * 7;
                        next[7 * stride + pd] += c;
                        next[8 * stride + pd] += c;
                        if pd > 0 {
                            next[5 * stride + (pd - 1)] += c;
                        }
                    }
                    2 => {
                        next[3 * stride + pd] += c;
                        next[4 * stride + pd] += c * 7;
                        next[7 * stride + pd] += c;
                        next[8 * stride + pd] += c;
                        if pd > 0 {
                            next[5 * stride + (pd - 1)] += c;
                        }
                    }
                    3 => {
                        next[4 * stride + pd] += c * 7;
                        next[7 * stride + pd] += c;
                        next[8 * stride + pd] += c;
                        if pd > 0 {
                            next[5 * stride + (pd - 1)] += c;
                        }
                    }
                    5 => {
                        next[4 * stride + pd] += c * 7;
                        next[7 * stride + pd] += c;
                        if pd > 0 {
                            next[5 * stride + (pd - 1)] += c;
                        }
                    }
                    6 => {
                        next[4 * stride + pd] += c * 7;
                        if pd > 0 {
                            next[5 * stride + (pd - 1)] += c;
                        }
                    }
                    7 => {
                        next[4 * stride + pd] += c * 6;
                        if pd > 0 {
                            next[5 * stride + (pd - 1)] += c;
                        }
                    }
                    8 => {
                        next[9 * stride + pd] += c * 2;
                        next[10 * stride + pd] += c;
                        next[11 * stride + pd] += c * 7;
                    }
                    9 => {
                        next[11 * stride + pd] += c * 10;
                        next[12 * stride + pd] += c;
                    }
                    10 => {
                        next[11 * stride + pd] += c;
                        next[12 * stride + pd] += c;
                    }
                    11 => {
                        next[12 * stride + pd] += c;
                    }
                    12 => {
                        next[13 * stride + pd] += c * 2;
                        next[14 * stride + pd] += c;
                        next[15 * stride + pd] += c * 7;
                    }
                    13 => {
                        next[15 * stride + pd] += c * 10;
                        next[6 * stride + pd] += c;
                    }
                    14 => {
                        next[15 * stride + pd] += c;
                        next[6 * stride + pd] += c;
                    }
                    15 => {
                        next[6 * stride + pd] += c;
                    }
                    _ => unreachable!(),
                }
            }
        }
        std::mem::swap(&mut cur, &mut next);
    }

    cur[stride]
        + cur[2 * stride]
        + cur[3 * stride]
        + cur[5 * stride]
        + cur[6 * stride]
        + cur[7 * stride]
}

// ===========================================================================
// Fast `=` RHS Formatting / Masking
// ===========================================================================

#[inline]
pub(crate) fn format_eq_rhs_exact(val: i64, rhs_slots: usize, out: &mut [u8; 20]) -> Option<u32> {
    match rhs_slots {
        1 => {
            if (0..=9).contains(&val) {
                let d = val as u8;
                out[0] = b'0' + d;
                Some(1u32 << d)
            } else {
                None
            }
        }
        2 => {
            if val == 0 {
                out[0] = b'-';
                out[1] = b'0';
                Some(BIT_MINUS | 1u32)
            } else if (-9..0).contains(&val) {
                let d = (-val) as u8;
                out[0] = b'-';
                out[1] = b'0' + d;
                Some(BIT_MINUS | (1u32 << d))
            } else if (10..=99).contains(&val) {
                let hi = (val / 10) as u8;
                let lo = (val % 10) as u8;
                out[0] = b'0' + hi;
                out[1] = b'0' + lo;
                Some((1u32 << hi) | (1u32 << lo))
            } else {
                None
            }
        }
        3 => {
            if (100..=999).contains(&val) {
                let d0 = (val / 100) as u8;
                let rem = (val % 100) as u8;
                let d1 = rem / 10;
                let d2 = rem % 10;
                out[0] = b'0' + d0;
                out[1] = b'0' + d1;
                out[2] = b'0' + d2;
                Some((1u32 << d0) | (1u32 << d1) | (1u32 << d2))
            } else if (-99..=-10).contains(&val) {
                let abs = (-val) as u8;
                let d0 = abs / 10;
                let d1 = abs % 10;
                out[0] = b'-';
                out[1] = b'0' + d0;
                out[2] = b'0' + d1;
                Some(BIT_MINUS | (1u32 << d0) | (1u32 << d1))
            } else {
                None
            }
        }
        4 => {
            if (1000..=9999).contains(&val) {
                let hi = (val / 100) as u8;
                let lo = (val % 100) as u8;
                let d0 = hi / 10;
                let d1 = hi % 10;
                let d2 = lo / 10;
                let d3 = lo % 10;
                out[0] = b'0' + d0;
                out[1] = b'0' + d1;
                out[2] = b'0' + d2;
                out[3] = b'0' + d3;
                Some((1u32 << d0) | (1u32 << d1) | (1u32 << d2) | (1u32 << d3))
            } else if (-999..=-100).contains(&val) {
                let abs = (-val) as u16;
                let d0 = (abs / 100) as u8;
                let rem = (abs % 100) as u8;
                let d1 = rem / 10;
                let d2 = rem % 10;
                out[0] = b'-';
                out[1] = b'0' + d0;
                out[2] = b'0' + d1;
                out[3] = b'0' + d2;
                Some(BIT_MINUS | (1u32 << d0) | (1u32 << d1) | (1u32 << d2))
            } else {
                None
            }
        }
        _ => {
            if rhs_slots <= 18 {
                let p10_hi = 10i64.pow(rhs_slots as u32);
                let p10_lo = p10_hi / 10;
                let p10_neg_hi = -(p10_lo / 10);
                let p10_neg_lo = -(p10_lo - 1);
                if !((p10_lo..p10_hi).contains(&val) || (p10_neg_lo..=p10_neg_hi).contains(&val)) {
                    return None;
                }
            }
            let len = write_i64_decimal(val, out);
            if len != rhs_slots {
                return None;
            }
            let mut mask = 0u32;
            for &b in &out[..len] {
                mask |= 1u32 << idx_of(b);
            }
            Some(mask)
        }
    }
}

// ===========================================================================
// Score Upper Bound for Branch-and-Bound Pruning (Pass 2)
// ===========================================================================

#[derive(Clone)]
pub(crate) struct ScoreModel {
    pub weights: [f64; CHARSET_LEN],
    pub ranked_weights: [f64; CHARSET_LEN],
    pub rank_bit: [u32; CHARSET_LEN],
    pub gt_weight: f64,
    pub eq_weight: f64,
}

impl ScoreModel {
    pub fn new(probs: &[f64; CHARSET_LEN], top5_mask: u32) -> Self {
        let mut weights = [0.0f64; CHARSET_LEN];
        for i in 0..CHARSET_LEN {
            weights[i] = probs[i]
                + if (top5_mask & (1u32 << i)) != 0 {
                    50.0
                } else {
                    0.0
                };
        }
        let mut order: [usize; CHARSET_LEN] = core::array::from_fn(|i| i);
        order.sort_by(|&a, &b| weights[b].total_cmp(&weights[a]));

        let mut ranked_weights = [0.0f64; CHARSET_LEN];
        let mut rank_bit = [0u32; CHARSET_LEN];
        for (r, &idx) in order.iter().enumerate() {
            ranked_weights[r] = weights[idx];
            rank_bit[idx] = 1u32 << r;
        }

        Self {
            weights,
            ranked_weights,
            rank_bit,
            gt_weight: weights[idx_of(b'>')],
            eq_weight: weights[idx_of(b'=')],
        }
    }

    #[inline]
    pub fn eval_mask(&self, mut mask: u32) -> (f64, u32) {
        let mut w = 0.0f64;
        let mut rm = 0u32;
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            w += self.weights[i];
            rm |= self.rank_bit[i];
            mask &= mask - 1;
        }
        (w, rm)
    }

    #[inline]
    pub fn upper_bound(&self, current_weight: f64, rank_used: u32, rem: usize) -> f64 {
        let mut ub = current_weight;
        let mut avail = (!rank_used) & ((1u32 << CHARSET_LEN) - 1);
        let mut left = rem;
        while left > 0 && avail != 0 {
            let r = avail.trailing_zeros() as usize;
            ub += self.ranked_weights[r];
            avail &= avail - 1;
            left -= 1;
        }
        ub
    }
}

pub(crate) struct SharedThreshold {
    bits: AtomicU64,
}

impl SharedThreshold {
    pub fn new() -> Self {
        Self {
            bits: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn load(&self) -> f64 {
        let b = self.bits.load(Ordering::Relaxed);
        if b == 0 {
            f64::NEG_INFINITY
        } else {
            f64::from_bits(b)
        }
    }

    #[inline]
    pub fn raise(&self, score: f64) {
        if score > 0.0 && score.is_finite() {
            self.bits.fetch_max(score.to_bits(), Ordering::Relaxed);
        }
    }
}

struct MitmScorePruner<'a> {
    model: &'a ScoreModel,
    shared: &'a SharedThreshold,
    threshold: f64,
    other_slots: usize,
    max_other_gt_weight: f64,
    gt_rank_bit: u32,
    eq_rank_bit: u32,
    eq_rhs_rank_mask: u32,
    digit_rank_mask: u32,
    /// Conservative global upper bound on ANY `=` equation of this `length`.
    /// When `threshold > max_eq_score`, the `=` bound check is skipped completely.
    max_eq_score: f64,
}

impl<'a> MitmScorePruner<'a> {
    fn new(
        model: &'a ScoreModel,
        shared: &'a SharedThreshold,
        length: usize,
        other_slots: usize,
        max_other_gt_weight: f64,
    ) -> Self {
        let mut digit_rank_mask = 0u32;
        for d in 0..10 {
            digit_rank_mask |= model.rank_bit[d];
        }
        let eq_rhs_rank_mask = digit_rank_mask | model.rank_bit[idx_of(b'-')];
        let gt_rank_bit = model.rank_bit[idx_of(b'>')];
        let eq_rank_bit = model.rank_bit[idx_of(b'=')];
        // Any `=` equation cannot contain `>`, contains `=`, and has `length - 1`
        // remaining characters.
        let max_eq_score =
            model.upper_bound(model.eq_weight, gt_rank_bit | eq_rank_bit, length - 1);
        Self {
            model,
            shared,
            threshold: shared.load(),
            other_slots,
            max_other_gt_weight,
            gt_rank_bit,
            eq_rank_bit,
            eq_rhs_rank_mask,
            digit_rank_mask,
            max_eq_score,
        }
    }

    #[inline]
    fn sync_threshold(&mut self, local_min: f64) {
        let s = self.shared.load();
        let best = local_min.max(s);
        if best > self.threshold {
            self.threshold = best;
        }
        if local_min > s {
            self.shared.raise(local_min);
        }
    }

    #[inline]
    fn can_beat(&self, cur_w: f64, rank_used: u32, rem_e: usize) -> bool {
        if self.threshold <= 0.0 {
            return true;
        }
        let gt_base_w = cur_w + self.model.gt_weight;
        let gt_rank = rank_used | self.gt_rank_bit;
        let ub_gt = if self.other_slots == 1 {
            // The 1-char other side is strictly a digit `0..=9`!
            let avail_d = self.digit_rank_mask & !gt_rank;
            let best_other_d = if avail_d != 0 {
                self.model.ranked_weights[avail_d.trailing_zeros() as usize]
            } else {
                0.0
            };
            let ub_all = self.model.upper_bound(gt_base_w, gt_rank, rem_e + 1);
            let ub_cap = self.model.upper_bound(gt_base_w, gt_rank, rem_e) + best_other_d;
            ub_all.min(ub_cap)
        } else {
            let ub_all = self
                .model
                .upper_bound(gt_base_w, gt_rank, rem_e + self.other_slots);
            let ub_cap =
                self.model.upper_bound(gt_base_w, gt_rank, rem_e) + self.max_other_gt_weight;
            ub_all.min(ub_cap)
        };
        if ub_gt + SCORE_EPS >= self.threshold {
            return true;
        }

        // Fast skip: if no `=` equation of this length can reach `threshold`,
        // avoid computing the `=` upper bound entirely.
        if self.max_eq_score + SCORE_EPS < self.threshold {
            return false;
        }

        let eq_base_w = cur_w + self.model.eq_weight;
        let eq_rank = rank_used | self.eq_rank_bit;
        let ub_eq_e = self.model.upper_bound(eq_base_w, eq_rank, rem_e);
        let mut avail_rhs = self.eq_rhs_rank_mask & !eq_rank;
        let mut ub_eq = ub_eq_e;
        let mut left = self.other_slots;
        while left > 0 && avail_rhs != 0 {
            let r = avail_rhs.trailing_zeros() as usize;
            ub_eq += self.model.ranked_weights[r];
            avail_rhs &= avail_rhs - 1;
            left -= 1;
        }
        ub_eq + SCORE_EPS >= self.threshold
    }
}

// ===========================================================================
// Ultra-Fast Sub-Expression Generator (with rem==2 & rem==3 prefix-factoring
// and O(1) closed-form s==1 batch counting)
// ===========================================================================

/// Monomorphized sink for sub-expression enumeration.
trait ExprConsumer {
    /// Whether `expr` slice bytes must be written before calling `on_expr`.
    /// False in Pass 1 (which only needs `val`, `mask`, and branch-constant
    /// `starts_with_zero`), eliminating leaf byte stores on the hot path.
    const NEEDS_BYTES: bool;

    /// Whether the consumer supports O(1) closed-form `s == 1` batch shortcuts
    /// (for all-`>= 10` or all-`<= -1` digit/two-digit families).
    const S1_BATCH: bool = false;

    fn on_expr(
        &mut self,
        expr: &[u8],
        val: i64,
        mask: u32,
        pruner: Option<&mut MitmScorePruner<'_>>,
    );

    /// O(1) closed form when all 10 single digits `0..=9` yield `val >= 10`.
    #[inline]
    fn on_s1_d09_ge10(&mut self, _base_mask: u32) {}
    /// O(1) closed form when all 10 single digits `0..=9` yield `val <= -1`.
    #[inline]
    fn on_s1_d09_le_neg1(&mut self, _base_mask: u32) {}
    /// O(1) closed form when all 9 digits `1..=9` yield `val >= 10`.
    #[inline]
    fn on_s1_d19_ge10(&mut self, _base_mask: u32) {}
    /// O(1) closed form when all 9 digits `1..=9` yield `val <= -1`.
    #[inline]
    fn on_s1_d19_le_neg1(&mut self, _base_mask: u32) {}
    /// O(1) closed form when all 21 two-digit numbers `10..=30` yield `val >= 10`.
    #[inline]
    fn on_s1_two_digit_ge10(&mut self, _base_mask: u32) {}
    /// O(1) closed form when all 21 two-digit numbers `10..=30` yield `val <= -1`.
    #[inline]
    fn on_s1_two_digit_le_neg1(&mut self, _base_mask: u32) {}

    /// Deferred per-prefix S1 helpers (used only when `S1_BATCH` is true).
    #[inline]
    fn s1_record_digit(
        &mut self,
        _used_mask: u32,
        _op_bit: u32,
        _d: usize,
        _val: i64,
        _op_ge10: &mut u64,
        _op_le_neg1: &mut u64,
    ) {
    }
    #[inline]
    fn s1_record_extra(
        &mut self,
        _used_mask: u32,
        _op_bit: u32,
        _extra_mask: u32,
        _val: i64,
        _op_ge10: &mut u64,
        _op_le_neg1: &mut u64,
    ) {
    }
    #[inline]
    fn s1_add_op_deferred(&mut self, _op_idx: usize, _op_ge10: u64, _op_le_neg1: u64) {}
    #[inline]
    fn s1_flush_prefix(&mut self, _base_mask: u32, _ge10: u64, _le_neg1: u64) {}
}

struct NoPruneConsumer<const NEEDS_BYTES: bool, F>(F);

impl<const NEEDS_BYTES: bool, F> ExprConsumer for NoPruneConsumer<NEEDS_BYTES, F>
where
    F: FnMut(&[u8], i64, u32),
{
    const NEEDS_BYTES: bool = NEEDS_BYTES;

    #[inline(always)]
    fn on_expr(
        &mut self,
        expr: &[u8],
        val: i64,
        mask: u32,
        _pruner: Option<&mut MitmScorePruner<'_>>,
    ) {
        (self.0)(expr, val, mask);
    }
}

struct PrunedConsumer<F>(F);

impl<F> ExprConsumer for PrunedConsumer<F>
where
    F: FnMut(&[u8], i64, u32, &mut MitmScorePruner<'_>),
{
    const NEEDS_BYTES: bool = true;

    #[inline(always)]
    fn on_expr(
        &mut self,
        expr: &[u8],
        val: i64,
        mask: u32,
        pruner: Option<&mut MitmScorePruner<'_>>,
    ) {
        (self.0)(expr, val, mask, pruner.unwrap());
    }
}

/// Specialized Pass-1 accumulator for `s == 1` (`m == length - 2`), which
/// accounts for ~85-90% of all Pass-1 work on L >= 8.
///
/// Avoids LUT lookups, `HistAccum`, and `eq_buf` formatting, and supports O(1)
/// closed-form batching of entire `0..=9`, `1..=9`, and `10..=30` leaf families!
struct Pass1S1Consumer<'a> {
    sink: &'a mut CountSink,
    starts_with_zero: bool,
    valid_lhs_m: u64,
    eq_searched: u64,
    r1_hits: [u64; 11],
    l1_hits: [u64; 10],
    // Deferred missing-digit baselines for closed-form batches (eliminates the
    // `missing` digit loop completely from the hot path!).
    b_d09_ge10: u64,
    b_d09_le_neg1: u64,
    b_d19_ge10: u64,
    b_d19_le_neg1: u64,
    b_2d_ge10: u64,
    b_2d_le_neg1: u64,
}

impl<'a> Pass1S1Consumer<'a> {
    #[inline]
    fn new(sink: &'a mut CountSink, starts_with_zero: bool) -> Self {
        Self {
            sink,
            starts_with_zero,
            valid_lhs_m: 0,
            eq_searched: 0,
            r1_hits: [0; 11],
            l1_hits: [0; 10],
            b_d09_ge10: 0,
            b_d09_le_neg1: 0,
            b_d19_ge10: 0,
            b_d19_le_neg1: 0,
            b_2d_ge10: 0,
            b_2d_le_neg1: 0,
        }
    }

    #[inline]
    fn flush(self) -> (u64, u64) {
        let mut suffix_r = 0u64;
        for c in (1..=10).rev() {
            let h = self.r1_hits[c];
            suffix_r += h;
            self.sink.total += h * (c as u64);
            self.sink.char_counts[c - 1] += suffix_r;
        }

        let mut suffix_l = 0u64;
        for k in (1..=9).rev() {
            let h = self.l1_hits[k];
            suffix_l += h;
            self.sink.total += h * (k as u64);
            self.sink.char_counts[10 - k] += suffix_l;
        }

        // Flush missing-digit baselines once per branch:
        // - `b_d09_ge10`: missing digit d in 0..=9 gets +9 (19 - 10)
        // - `b_d09_le_neg1`: missing digit 0 gets +9, digits 1..=9 get +8 (18 - 10)
        // - `b_d19_ge10`: missing digit 0 gets +0 (9 - 9), digits 1..=9 get +9 (18 - 9)
        // - `b_d19_le_neg1`: missing digit 0 gets +0, digits 1..=9 get +8 (17 - 9)
        // - `b_2d_ge10`: missing digit d gets TWO_DIGIT_GE10_BASE[d]
        // - `b_2d_le_neg1`: missing digit d gets TWO_DIGIT_LE_NEG1_BASE[d]
        self.sink.char_counts[0] += 9 * (self.b_d09_ge10 + self.b_d09_le_neg1)
            + TWO_DIGIT_GE10_BASE[0] * self.b_2d_ge10
            + TWO_DIGIT_LE_NEG1_BASE[0] * self.b_2d_le_neg1;
        let common_d19 =
            9 * (self.b_d09_ge10 + self.b_d19_ge10) + 8 * (self.b_d09_le_neg1 + self.b_d19_le_neg1);
        for d in 1..10 {
            self.sink.char_counts[d] += common_d19
                + TWO_DIGIT_GE10_BASE[d] * self.b_2d_ge10
                + TWO_DIGIT_LE_NEG1_BASE[d] * self.b_2d_le_neg1;
        }

        (self.valid_lhs_m, self.eq_searched)
    }

    /// Flush deferred `(prefix_ge10, prefix_le_neg1)` counts for `base_mask`
    /// ONCE per prefix (instead of per leaf!), eliminating 95% of bit loops.
    #[inline]
    fn flush_prefix_deferred(&mut self, base_mask: u32, ge10: u64, le_neg1: u64) {
        if ge10 == 0 && le_neg1 == 0 {
            return;
        }
        if !self.starts_with_zero {
            self.valid_lhs_m += ge10 + le_neg1;
        }
        self.r1_hits[10] += ge10;
        self.l1_hits[9] += le_neg1;
        let add_other = 10 * ge10 + 9 * le_neg1;
        self.sink.char_counts[22] += add_other; // BIT_GT
        if (base_mask & 1) != 0 {
            self.sink.char_counts[0] += 9 * (ge10 + le_neg1);
        }
        let add_d19 = 9 * ge10 + 8 * le_neg1;
        let mut d19 = base_mask & 0x3FE;
        while d19 != 0 {
            let i = d19.trailing_zeros() as usize;
            self.sink.char_counts[i] += add_d19;
            d19 &= d19 - 1;
        }
        let mut o = base_mask & !0x3FF;
        while o != 0 {
            let i = o.trailing_zeros() as usize;
            self.sink.char_counts[i] += add_other;
            o &= o - 1;
        }
    }

    /// Record ONE single-digit leaf `(d, val)` under `(used_mask, op_bit)`,
    /// deferring `used_mask` and `op_bit` updates to once per op/prefix!
    #[inline(always)]
    fn record_deferred_digit(
        &mut self,
        used_mask: u32,
        op_bit: u32,
        d: usize,
        val: i64,
        op_ge10: &mut u64,
        op_le_neg1: &mut u64,
    ) {
        if val >= 10 {
            if !self.starts_with_zero {
                *op_ge10 += 1;
                if (used_mask & (1u32 << d)) == 0 {
                    self.sink.char_counts[d] += 9;
                }
            }
        } else if val <= -1 {
            *op_le_neg1 += 1;
            if (used_mask & (1u32 << d)) == 0 {
                self.sink.char_counts[d] += if d == 0 { 9 } else { 8 };
            }
        } else {
            self.on_expr_small_range(val as usize, used_mask | op_bit | (1u32 << d));
        }
    }

    /// Record ONE two-char leaf (`extra_mask` containing only new digit/fact bits)
    /// under `(used_mask, op_bit)`, deferring `used_mask` & `op_bit` updates!
    #[inline(always)]
    fn record_deferred_extra(
        &mut self,
        used_mask: u32,
        op_bit: u32,
        extra_mask: u32,
        val: i64,
        op_ge10: &mut u64,
        op_le_neg1: &mut u64,
    ) {
        if val >= 10 {
            if !self.starts_with_zero {
                *op_ge10 += 1;
                let mut diff = extra_mask & !used_mask;
                while diff != 0 {
                    let i = diff.trailing_zeros() as usize;
                    self.sink.char_counts[i] += if i < 10 { 9 } else { 10 };
                    diff &= diff - 1;
                }
            }
        } else if val <= -1 {
            *op_le_neg1 += 1;
            let mut diff = extra_mask & !used_mask;
            while diff != 0 {
                let i = diff.trailing_zeros() as usize;
                self.sink.char_counts[i] += if (1..10).contains(&i) { 8 } else { 9 };
                diff &= diff - 1;
            }
        } else {
            self.on_expr_small_range(val as usize, used_mask | op_bit | extra_mask);
        }
    }
    /// Slow path for `val in 0..=9` (~10% of leaves) — kept out of line so the
    /// hot `val >= 10` and `val <= -1` paths stay tiny in L1i cache.
    #[cold]
    #[inline(never)]
    fn on_expr_small_range(&mut self, v: usize, mask: u32) {
        let k = 9 - v;
        if k > 0 {
            self.l1_hits[k] += 1;
            let k64 = k as u64;
            let l_base_bits: u32 = ((1u32 << 10) - 1) ^ ((1u32 << (v + 1)) - 1);
            let mut overlap = mask & l_base_bits;
            let k_minus_1 = k64 - 1;
            if k_minus_1 > 0 {
                while overlap != 0 {
                    let i = overlap.trailing_zeros() as usize;
                    self.sink.char_counts[i] += k_minus_1;
                    overlap &= overlap - 1;
                }
            }
            let mut rest = (mask & !l_base_bits) | BIT_GT;
            while rest != 0 {
                let i = rest.trailing_zeros() as usize;
                self.sink.char_counts[i] += k64;
                rest &= rest - 1;
            }
        }

        if !self.starts_with_zero {
            self.valid_lhs_m += 1;
            if v > 0 {
                self.r1_hits[v] += 1;
                let v64 = v as u64;
                let r_base_bits: u32 = (1u32 << v) - 1;
                let mut overlap = mask & r_base_bits;
                let v_minus_1 = v64 - 1;
                if v_minus_1 > 0 {
                    while overlap != 0 {
                        let i = overlap.trailing_zeros() as usize;
                        self.sink.char_counts[i] += v_minus_1;
                        overlap &= overlap - 1;
                    }
                }
                let mut rest = (mask & !r_base_bits) | BIT_GT;
                while rest != 0 {
                    let i = rest.trailing_zeros() as usize;
                    self.sink.char_counts[i] += v64;
                    rest &= rest - 1;
                }
            }

            self.eq_searched += 1;
            add_mask_to_count_sink(self.sink, mask | BIT_EQ | (1u32 << v));
        }
    }
}

impl ExprConsumer for Pass1S1Consumer<'_> {
    const NEEDS_BYTES: bool = false;
    const S1_BATCH: bool = true;

    #[inline]
    fn on_expr(
        &mut self,
        _expr: &[u8],
        val: i64,
        mask: u32,
        _pruner: Option<&mut MitmScorePruner<'_>>,
    ) {
        if val >= 10 {
            if !self.starts_with_zero {
                self.valid_lhs_m += 1;
                self.r1_hits[10] += 1;
                let mut d = mask & 0x3FF;
                while d != 0 {
                    let i = d.trailing_zeros() as usize;
                    self.sink.char_counts[i] += 9;
                    d &= d - 1;
                }
                let mut o = (mask & !0x3FF) | BIT_GT;
                while o != 0 {
                    let i = o.trailing_zeros() as usize;
                    self.sink.char_counts[i] += 10;
                    o &= o - 1;
                }
            }
            return;
        }

        if val <= -1 {
            if !self.starts_with_zero {
                self.valid_lhs_m += 1;
            }
            self.l1_hits[9] += 1;
            let mut d19 = mask & 0x3FE;
            while d19 != 0 {
                let i = d19.trailing_zeros() as usize;
                self.sink.char_counts[i] += 8;
                d19 &= d19 - 1;
            }
            let mut o = (mask & !0x3FE) | BIT_GT;
            while o != 0 {
                let i = o.trailing_zeros() as usize;
                self.sink.char_counts[i] += 9;
                o &= o - 1;
            }
            return;
        }

        self.on_expr_small_range(val as usize, mask);
    }

    #[inline(always)]
    fn on_s1_d09_ge10(&mut self, base_mask: u32) {
        if self.starts_with_zero {
            return;
        }
        self.valid_lhs_m += 10;
        self.r1_hits[10] += 10;
        self.b_d09_ge10 += 1;
        // Present digits: 90 - 9 = 81; non-digits: 100.
        let mut dmask = base_mask & 0x3FF;
        while dmask != 0 {
            let d = dmask.trailing_zeros() as usize;
            self.sink.char_counts[d] += 81;
            dmask &= dmask - 1;
        }
        let mut omask = (base_mask & !0x3FF) | BIT_GT;
        while omask != 0 {
            let i = omask.trailing_zeros() as usize;
            self.sink.char_counts[i] += 100;
            omask &= omask - 1;
        }
    }

    #[inline(always)]
    fn on_s1_d09_le_neg1(&mut self, base_mask: u32) {
        if !self.starts_with_zero {
            self.valid_lhs_m += 10;
        }
        self.l1_hits[9] += 10;
        self.b_d09_le_neg1 += 1;
        // Present digit 0: 90 - 9 = 81; present digits 1..=9: 80 - 8 = 72; non-digits: 90.
        if (base_mask & 1) != 0 {
            self.sink.char_counts[0] += 81;
        }
        let mut dmask = base_mask & 0x3FE;
        while dmask != 0 {
            let d = dmask.trailing_zeros() as usize;
            self.sink.char_counts[d] += 72;
            dmask &= dmask - 1;
        }
        let mut omask = (base_mask & !0x3FF) | BIT_GT;
        while omask != 0 {
            let i = omask.trailing_zeros() as usize;
            self.sink.char_counts[i] += 90;
            omask &= omask - 1;
        }
    }

    #[inline(always)]
    fn on_s1_d19_ge10(&mut self, base_mask: u32) {
        if self.starts_with_zero {
            return;
        }
        self.valid_lhs_m += 9;
        self.r1_hits[10] += 9;
        self.b_d19_ge10 += 1;
        // Present digit 0: 81 - 0 = 81; present digits 1..=9: 81 - 9 = 72; non-digits: 90.
        if (base_mask & 1) != 0 {
            self.sink.char_counts[0] += 81;
        }
        let mut dmask = base_mask & 0x3FE;
        while dmask != 0 {
            let d = dmask.trailing_zeros() as usize;
            self.sink.char_counts[d] += 72;
            dmask &= dmask - 1;
        }
        let mut omask = (base_mask & !0x3FF) | BIT_GT;
        while omask != 0 {
            let i = omask.trailing_zeros() as usize;
            self.sink.char_counts[i] += 90;
            omask &= omask - 1;
        }
    }

    #[inline(always)]
    fn on_s1_d19_le_neg1(&mut self, base_mask: u32) {
        if !self.starts_with_zero {
            self.valid_lhs_m += 9;
        }
        self.l1_hits[9] += 9;
        self.b_d19_le_neg1 += 1;
        // Present digit 0: 81; present digits 1..=9: 72 - 8 = 64; non-digits: 81.
        if (base_mask & 1) != 0 {
            self.sink.char_counts[0] += 81;
        }
        let mut dmask = base_mask & 0x3FE;
        while dmask != 0 {
            let d = dmask.trailing_zeros() as usize;
            self.sink.char_counts[d] += 64;
            dmask &= dmask - 1;
        }
        let mut omask = (base_mask & !0x3FF) | BIT_GT;
        while omask != 0 {
            let i = omask.trailing_zeros() as usize;
            self.sink.char_counts[i] += 81;
            omask &= omask - 1;
        }
    }

    #[inline(always)]
    fn on_s1_two_digit_ge10(&mut self, base_mask: u32) {
        if self.starts_with_zero {
            return;
        }
        self.valid_lhs_m += 21;
        self.r1_hits[10] += 21;
        self.b_2d_ge10 += 1;
        let mut dmask = base_mask & 0x3FF;
        while dmask != 0 {
            let d = dmask.trailing_zeros() as usize;
            self.sink.char_counts[d] += TWO_DIGIT_GE10_PRESENT_DELTA[d];
            dmask &= dmask - 1;
        }
        let mut omask = (base_mask & !0x3FF) | BIT_GT;
        while omask != 0 {
            let i = omask.trailing_zeros() as usize;
            self.sink.char_counts[i] += 210;
            omask &= omask - 1;
        }
    }

    #[inline(always)]
    fn on_s1_two_digit_le_neg1(&mut self, base_mask: u32) {
        if !self.starts_with_zero {
            self.valid_lhs_m += 21;
        }
        self.l1_hits[9] += 21;
        self.b_2d_le_neg1 += 1;
        let mut dmask = base_mask & 0x3FF;
        while dmask != 0 {
            let d = dmask.trailing_zeros() as usize;
            self.sink.char_counts[d] += TWO_DIGIT_LE_NEG1_PRESENT_DELTA[d];
            dmask &= dmask - 1;
        }
        let mut omask = (base_mask & !0x3FF) | BIT_GT;
        while omask != 0 {
            let i = omask.trailing_zeros() as usize;
            self.sink.char_counts[i] += 189;
            omask &= omask - 1;
        }
    }

    #[inline(always)]
    fn s1_record_digit(
        &mut self,
        used_mask: u32,
        op_bit: u32,
        d: usize,
        val: i64,
        op_ge10: &mut u64,
        op_le_neg1: &mut u64,
    ) {
        self.record_deferred_digit(used_mask, op_bit, d, val, op_ge10, op_le_neg1);
    }

    #[inline(always)]
    fn s1_record_extra(
        &mut self,
        used_mask: u32,
        op_bit: u32,
        extra_mask: u32,
        val: i64,
        op_ge10: &mut u64,
        op_le_neg1: &mut u64,
    ) {
        self.record_deferred_extra(used_mask, op_bit, extra_mask, val, op_ge10, op_le_neg1);
    }

    #[inline(always)]
    fn s1_add_op_deferred(&mut self, op_idx: usize, op_ge10: u64, op_le_neg1: u64) {
        self.sink.char_counts[op_idx] += 10 * op_ge10 + 9 * op_le_neg1;
    }

    #[inline(always)]
    fn s1_flush_prefix(&mut self, base_mask: u32, ge10: u64, le_neg1: u64) {
        self.flush_prefix_deferred(base_mask, ge10, le_neg1);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum GenPrev {
    Start = 0,
    Dig = 1,
    BinOp = 2,
    PermA = 3,
    OpenParen = 4,
    CloseParen = 5,
    CloseFloor = 6,
    Fact = 7,
    FloorOpen = 8,
    FloorNum = 9,
    FloorSlash = 10,
    FloorDen = 11,
}

#[derive(Clone)]
struct ExprBranch {
    len: u8,
    prefix: [u8; 8],
    prev: GenPrev,
    prev_char: u8,
    num_val: u8,
    prev_a_lhs: u8,
    paren_depth: u8,
    used_mask: u32,
    target_len: usize,
}

struct EnumParams<'a> {
    target_len: usize,
    expr: [u8; 32],
    pruner: Option<MitmScorePruner<'a>>,
}

fn collect_expr_branches(target_len: usize, cut_depth: usize) -> Vec<ExprBranch> {
    let mut branches = Vec::new();
    let mut expr = [0u8; 32];
    collect_expr_branches_rec(
        0,
        target_len,
        cut_depth,
        &mut expr,
        GenPrev::Start,
        0,
        0,
        0,
        0,
        0,
        &mut branches,
    );
    branches
}

#[allow(clippy::too_many_arguments)]
fn collect_expr_branches_rec(
    idx: usize,
    target_len: usize,
    cut_depth: usize,
    expr: &mut [u8; 32],
    prev: GenPrev,
    prev_char: u8,
    num_val: u8,
    prev_a_lhs: u8,
    pd: u8,
    used_mask: u32,
    out: &mut Vec<ExprBranch>,
) {
    if idx == cut_depth {
        let mut prefix = [0u8; 8];
        prefix[..idx].copy_from_slice(&expr[..idx]);
        out.push(ExprBranch {
            len: idx as u8,
            prefix,
            prev,
            prev_char,
            num_val,
            prev_a_lhs,
            paren_depth: pd,
            used_mask,
            target_len,
        });
        return;
    }

    let rem = target_len - idx;
    let pd_u = pd as usize;
    let mut cands = [0u8; CHARSET_LEN];
    let n = fill_gen_candidates(prev, prev_char, num_val, prev_a_lhs, pd_u, rem, &mut cands);
    for &ch in &cands[..n] {
        expr[idx] = ch;
        let (next_prev, next_num, next_a_lhs, next_pd) =
            step_gen_state(prev, num_val, ch, pd, used_mask);
        let next_mask = used_mask | (1u32 << idx_of(ch));
        collect_expr_branches_rec(
            idx + 1,
            target_len,
            cut_depth,
            expr,
            next_prev,
            ch,
            next_num,
            next_a_lhs,
            next_pd,
            next_mask,
            out,
        );
    }
}

#[inline]
fn fill_gen_candidates(
    prev: GenPrev,
    prev_char: u8,
    num_val: u8,
    prev_a_lhs: u8,
    pd: usize,
    rem: usize,
    out: &mut [u8; CHARSET_LEN],
) -> usize {
    let mut len = 0usize;
    macro_rules! push {
        ($b:expr) => {{
            out[len] = $b;
            len += 1;
        }};
    }

    match prev {
        GenPrev::FloorOpen => {
            if rem < pd + 4 {
                return 0;
            }
            for d in b'0'..=b'9' {
                push!(d);
            }
        }
        GenPrev::FloorNum => {
            if rem < pd + 3 {
                return 0;
            }
            if rem > pd + 3 {
                if num_val == 1 || num_val == 2 {
                    for d in b'0'..=b'9' {
                        push!(d);
                    }
                } else if num_val == 3 {
                    push!(b'0');
                }
            }
            push!(b'/');
        }
        GenPrev::FloorSlash => {
            if rem < pd + 2 {
                return 0;
            }
            for d in b'1'..=b'9' {
                push!(d);
            }
        }
        GenPrev::FloorDen => {
            if rem < pd + 1 {
                return 0;
            }
            if rem > pd + 1 {
                if num_val == 1 || num_val == 2 {
                    for d in b'0'..=b'9' {
                        push!(d);
                    }
                } else if num_val == 3 {
                    push!(b'0');
                }
            }
            push!(b']');
        }
        _ => {
            if rem < pd {
                return 0;
            }
            if rem == pd {
                if matches!(
                    prev,
                    GenPrev::Dig | GenPrev::CloseParen | GenPrev::CloseFloor | GenPrev::Fact
                ) {
                    push!(b')');
                }
                return len;
            }
            match prev {
                GenPrev::Start | GenPrev::BinOp | GenPrev::OpenParen => {
                    if rem == 1 && pd == 0 && matches!(prev_char, b'/' | b'%') {
                        for d in b'1'..=b'9' {
                            push!(d);
                        }
                    } else {
                        for d in b'0'..=b'9' {
                            push!(d);
                        }
                    }
                    if rem >= pd + 3 {
                        push!(b'(');
                    }
                    if rem >= pd + 5 {
                        push!(b'[');
                    }
                }
                GenPrev::PermA => {
                    let max_d = prev_a_lhs.min(9);
                    for d in 0..=max_d {
                        push!(b'0' + d);
                    }
                    if rem >= pd + 5 {
                        push!(b'[');
                    }
                }
                GenPrev::Dig => {
                    if num_val == 1 || num_val == 2 {
                        for d in b'0'..=b'9' {
                            push!(d);
                        }
                    } else if num_val == 3 {
                        push!(b'0');
                    }
                    if rem >= pd + 2 {
                        push!(b'+');
                        push!(b'-');
                        push!(b'*');
                        push!(b'/');
                        push!(b'%');
                        push!(b'^');
                        if num_val <= 10 {
                            push!(b'A');
                        }
                    }
                    if num_val <= 12 && !(rem == 2 && pd == 0) {
                        push!(b'!');
                    }
                    if rem >= pd + 5 {
                        push!(b'[');
                    }
                    if pd > 0 {
                        push!(b')');
                    }
                }
                GenPrev::CloseParen => {
                    if rem >= pd + 2 {
                        push!(b'+');
                        push!(b'-');
                        push!(b'*');
                        push!(b'/');
                        push!(b'%');
                        push!(b'^');
                    }
                    if pd > 0 {
                        push!(b')');
                    }
                }
                GenPrev::CloseFloor => {
                    if rem >= pd + 2 {
                        push!(b'+');
                        push!(b'-');
                        push!(b'*');
                        push!(b'/');
                        push!(b'%');
                        push!(b'^');
                        push!(b'A');
                    }
                    if pd > 0 {
                        push!(b')');
                    }
                }
                GenPrev::Fact => {
                    if rem >= pd + 2 {
                        push!(b'+');
                        push!(b'-');
                        push!(b'*');
                        push!(b'/');
                        push!(b'%');
                        push!(b'^');
                    }
                    if pd > 0 {
                        push!(b')');
                    }
                }
                _ => unreachable!(),
            }
        }
    }
    len
}

#[inline]
fn step_gen_state(
    prev: GenPrev,
    num_val: u8,
    ch: u8,
    pd: u8,
    used_mask: u32,
) -> (GenPrev, u8, u8, u8) {
    match prev {
        GenPrev::FloorOpen => (GenPrev::FloorNum, ch - b'0', 0, pd),
        GenPrev::FloorNum => {
            if ch == b'/' {
                (GenPrev::FloorSlash, 0, 0, pd)
            } else {
                (GenPrev::FloorNum, num_val * 10 + (ch - b'0'), 0, pd)
            }
        }
        GenPrev::FloorSlash => (GenPrev::FloorDen, ch - b'0', 0, pd),
        GenPrev::FloorDen => {
            if ch == b']' {
                (GenPrev::CloseFloor, 0, 0, pd)
            } else {
                (GenPrev::FloorDen, num_val * 10 + (ch - b'0'), 0, pd)
            }
        }
        _ => match ch {
            b'0'..=b'9' => {
                let d = ch - b'0';
                let next_val = if prev == GenPrev::Dig {
                    num_val * 10 + d
                } else {
                    d
                };
                (GenPrev::Dig, next_val, 0, pd)
            }
            b'+' | b'-' | b'*' | b'/' | b'%' | b'^' => (GenPrev::BinOp, 0, 0, pd),
            b'A' => {
                let a_lhs =
                    if prev == GenPrev::Dig && (used_mask & (BIT_PERM | BIT_OPEN_FLOOR)) == 0 {
                        num_val
                    } else {
                        10
                    };
                (GenPrev::PermA, 0, a_lhs, pd)
            }
            b'(' => (GenPrev::OpenParen, 0, 0, pd + 1),
            b')' => (GenPrev::CloseParen, 0, 0, pd - 1),
            b'[' => (GenPrev::FloorOpen, 0, 0, pd),
            b'!' => (GenPrev::Fact, 0, 0, pd),
            _ => unreachable!(),
        },
    }
}

fn enum_exprs_all<F>(target_len: usize, mut on_expr: F)
where
    F: FnMut(&[u8], i64, u32),
{
    let mut params = EnumParams {
        target_len,
        expr: [0u8; 32],
        pruner: None,
    };
    let mut consumer = NoPruneConsumer::<true, _>(|e: &[u8], v, m| on_expr(e, v, m));
    enum_exprs_rec::<false, _>(
        &mut params,
        0,
        GenPrev::Start,
        0,
        0,
        0,
        0,
        0,
        0.0,
        0,
        &mut consumer,
    );
}

fn enum_exprs_from_branch<const PRUNE_SCORE: bool, C: ExprConsumer>(
    branch: &ExprBranch,
    pruner: Option<MitmScorePruner<'_>>,
    consumer: &mut C,
) {
    let mut expr = [0u8; 32];
    let idx = branch.len as usize;
    expr[..idx].copy_from_slice(&branch.prefix[..idx]);

    let (cur_w, rank_used) = if PRUNE_SCORE {
        pruner.as_ref().unwrap().model.eval_mask(branch.used_mask)
    } else {
        (0.0, 0)
    };

    let mut params = EnumParams {
        target_len: branch.target_len,
        expr,
        pruner,
    };

    if PRUNE_SCORE {
        let rem = branch.target_len - idx;
        if !params
            .pruner
            .as_ref()
            .unwrap()
            .can_beat(cur_w, rank_used, rem)
        {
            return;
        }
    }

    enum_exprs_rec::<PRUNE_SCORE, C>(
        &mut params,
        idx,
        branch.prev,
        branch.prev_char,
        branch.num_val,
        branch.prev_a_lhs,
        branch.paren_depth,
        branch.used_mask,
        cur_w,
        rank_used,
        consumer,
    );
}

/// Cold fallback for `<prefix>^<d>` / `<prefix>A<d>` when `PartialEval`
/// cannot combine directly (chained `^` or `A`, or `eval_solver_partial` failed).
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_fallback_single_op_digits<const CLOSE_PAREN: bool, C: ExprConsumer>(
    params: &mut EnumParams<'_>,
    idx: usize,
    op_byte: u8,
    op_bit: u32,
    used_mask: u32,
    max_d: u8,
    consumer: &mut C,
) {
    let target_len = params.target_len;
    let op_mask = used_mask | op_bit;
    let has_div = (op_mask & BIT_DIV) != 0;
    params.expr[idx] = op_byte;
    if CLOSE_PAREN {
        params.expr[idx + 2] = b')';
    }
    for d in 0u8..=max_d {
        params.expr[idx + 1] = b'0' + d;
        let slice = &params.expr[..target_len];
        if let Some(val) = evaluate_solver_int_known(slice, false, has_div) {
            consumer.on_expr(slice, val, op_mask | (1u32 << d), params.pruner.as_mut());
        }
    }
}

#[cold]
#[inline(never)]
fn eval_fallback_two_char_pow_perm<C: ExprConsumer>(
    params: &mut EnumParams<'_>,
    idx: usize,
    do_pow: bool,
    do_perm: bool,
    num_val: u8,
    used_mask: u32,
    consumer: &mut C,
) {
    let target_len = params.target_len;
    let has_div = (used_mask & BIT_DIV) != 0;
    if do_pow {
        let op_mask = used_mask | BIT_POW;
        params.expr[idx] = b'^';
        for &(hi_b, lo_b, dmask) in &TWO_DIGIT_INFO {
            params.expr[idx + 1] = hi_b;
            params.expr[idx + 2] = lo_b;
            let slice = &params.expr[..target_len];
            if let Some(val) = evaluate_solver_int_known(slice, false, has_div) {
                consumer.on_expr(slice, val, op_mask | dmask, params.pruner.as_mut());
            }
        }
        params.expr[idx + 2] = b'!';
        let fmask = op_mask | BIT_FACT;
        for d in 0u8..=9 {
            params.expr[idx + 1] = b'0' + d;
            let slice = &params.expr[..target_len];
            if let Some(val) = evaluate_solver_int_known(slice, false, has_div) {
                consumer.on_expr(slice, val, fmask | (1u32 << d), params.pruner.as_mut());
            }
        }
    }
    if do_perm {
        let op_mask = used_mask | BIT_PERM;
        params.expr[idx] = b'A';
        if num_val == 10 || (used_mask & BIT_PERM) != 0 {
            params.expr[idx + 1] = b'1';
            params.expr[idx + 2] = b'0';
            let slice = &params.expr[..target_len];
            if let Some(val) = evaluate_solver_int_known(slice, false, has_div) {
                consumer.on_expr(
                    slice,
                    val,
                    op_mask | (1u32 << 1) | 1u32,
                    params.pruner.as_mut(),
                );
            }
        }
        params.expr[idx + 2] = b'!';
        let fmask = op_mask | BIT_FACT;
        for d in 0u8..=3 {
            params.expr[idx + 1] = b'0' + d;
            let slice = &params.expr[..target_len];
            if let Some(val) = evaluate_solver_int_known(slice, false, has_div) {
                consumer.on_expr(slice, val, fmask | (1u32 << d), params.pruner.as_mut());
            }
        }
    }
}

/// Helper macro: evaluate `expr` for compile-time literal divisors `2..=9` so
/// LLVM replaces hardware `idiv` (~25 cycles) with reciprocal `imul` (~3 cycles).
macro_rules! for_const_2_to_9 {
    ($d:ident => $body:block) => {{
        {
            const $d: i64 = 2;
            $body
        }
        {
            const $d: i64 = 3;
            $body
        }
        {
            const $d: i64 = 4;
            $body
        }
        {
            const $d: i64 = 5;
            $body
        }
        {
            const $d: i64 = 6;
            $body
        }
        {
            const $d: i64 = 7;
            $body
        }
        {
            const $d: i64 = 8;
            $body
        }
        {
            const $d: i64 = 9;
            $body
        }
    }};
}

/// Evaluate `<op><single_digit>` completions from a `PartialEval` state,
/// writing into `params.expr[idx..idx+2]` (and optional trailing `)` if
/// `CLOSE_PAREN` is true) and emitting to `consumer`.
/// Kept `#[inline(never)]` so `enum_exprs_rec` stays compact (< 4 KiB) in L1i.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn run_partial_op_single_digit<
    const PRUNE_SCORE: bool,
    const CLOSE_PAREN: bool,
    C: ExprConsumer,
>(
    params: &mut EnumParams<'_>,
    idx: usize,
    pe: &crate::evaluator::PartialEval,
    allow_perm: bool,
    num_val: u8,
    base_mask: u32,
    cur_w: f64,
    rank_used: u32,
    consumer: &mut C,
) {
    let target_len = params.target_len;
    let extra_mask = if CLOSE_PAREN { BIT_CLOSE_PAREN } else { 0 };
    let used_mask = base_mask | extra_mask;
    if CLOSE_PAREN && C::NEEDS_BYTES {
        params.expr[idx + 2] = b')';
    }

    let (base_w, base_rm) = if PRUNE_SCORE && CLOSE_PAREN {
        if let Some(ref pruner) = params.pruner {
            let rbit = pruner.model.rank_bit[18];
            let nw = if (rank_used & rbit) == 0 {
                cur_w + pruner.model.weights[18]
            } else {
                cur_w
            };
            (nw, rank_used | rbit)
        } else {
            (0.0, 0)
        }
    } else {
        (cur_w, rank_used)
    };

    // Per-prefix deferred counters (used only when `C::S1_BATCH && !PRUNE_SCORE`).
    let mut prefix_ge10: u64 = 0;
    let mut prefix_le_neg1: u64 = 0;

    macro_rules! emit_leaf_digit {
        ($op_bit:expr, $op_ge10:ident, $op_le_neg1:ident, $d:expr, $val:expr) => {{
            let d_u = $d as usize;
            if C::S1_BATCH && !PRUNE_SCORE {
                consumer.s1_record_digit(
                    used_mask,
                    $op_bit,
                    d_u,
                    $val,
                    &mut $op_ge10,
                    &mut $op_le_neg1,
                );
            } else {
                if C::NEEDS_BYTES {
                    params.expr[idx + 1] = b'0' + ($d as u8);
                }
                let leaf_mask = used_mask | $op_bit | (1u32 << d_u);
                let slice = &params.expr[..target_len];
                consumer.on_expr(slice, $val, leaf_mask, params.pruner.as_mut());
            }
        }};
    }

    macro_rules! finish_op_deferred {
        ($op_bit:expr, $op_idx:expr, $op_ge10:ident, $op_le_neg1:ident) => {{
            if C::S1_BATCH && !PRUNE_SCORE && ($op_ge10 != 0 || $op_le_neg1 != 0) {
                if (used_mask & $op_bit) == 0 {
                    consumer.s1_add_op_deferred($op_idx, $op_ge10, $op_le_neg1);
                }
                prefix_ge10 += $op_ge10;
                prefix_le_neg1 += $op_le_neg1;
            }
        }};
    }

    macro_rules! run_op_digits {
        ($op_byte:expr, $op_bit:expr, $op_idx:expr, $d_start:expr, $d_end:expr, $eval_fn:expr) => {{
            let (op_ok, op_w, op_rm) = if PRUNE_SCORE {
                if let Some(ref pruner) = params.pruner {
                    let rbit = pruner.model.rank_bit[$op_idx];
                    let nw = if (base_rm & rbit) == 0 {
                        base_w + pruner.model.weights[$op_idx]
                    } else {
                        base_w
                    };
                    (pruner.can_beat(nw, base_rm | rbit, 1), nw, base_rm | rbit)
                } else {
                    (true, 0.0, 0)
                }
            } else {
                (true, 0.0, 0)
            };
            if op_ok {
                if C::NEEDS_BYTES {
                    params.expr[idx] = $op_byte;
                }
                let mut op_ge10: u64 = 0;
                let mut op_le_neg1: u64 = 0;
                for d in $d_start..=$d_end {
                    let d_u = d as usize;
                    if PRUNE_SCORE {
                        if let Some(ref pruner) = params.pruner {
                            let dbit = pruner.model.rank_bit[d_u];
                            let lw = if (op_rm & dbit) == 0 {
                                op_w + pruner.model.weights[d_u]
                            } else {
                                op_w
                            };
                            if !pruner.can_beat(lw, op_rm | dbit, 0) {
                                continue;
                            }
                        }
                    }
                    if let Some(val) = ($eval_fn)(d) {
                        emit_leaf_digit!($op_bit, op_ge10, op_le_neg1, d, val);
                    }
                }
                finish_op_deferred!($op_bit, $op_idx, op_ge10, op_le_neg1);
            }
        }};
    }

    // Truly fractional check with generous 1e-3 ULP margin so IEEE 754 near-
    // integers like `(29/7)*7 = 29.000000000000004` (which round to exact ints
    // upon `+ 3`) are never skipped.
    let total_far_from_int =
        !pe.is_i64 && pe.total_f.abs() < 1e12 && (pe.total_f - pe.total_f.round()).abs() > 1e-3;

    // `+`: O(1) closed form for S1_BATCH, or instant skip when `total_far_from_int`!
    if C::S1_BATCH && !PRUNE_SCORE && pe.is_i64 && pe.total_i >= 10 && pe.total_i <= (1i64 << 51) {
        consumer.on_s1_d09_ge10(used_mask | BIT_ADD);
    } else if C::S1_BATCH
        && !PRUNE_SCORE
        && pe.is_i64
        && pe.total_i <= -10
        && pe.total_i >= -(1i64 << 51)
    {
        consumer.on_s1_d09_le_neg1(used_mask | BIT_ADD);
    } else if !total_far_from_int {
        run_op_digits!(b'+', BIT_ADD, 10, 0i64, 9i64, |d| pe.apply_add(d));
    }

    // `-`: O(1) closed form for S1_BATCH, or instant skip when `total_far_from_int`!
    if C::S1_BATCH && !PRUNE_SCORE && pe.is_i64 && pe.total_i >= 19 && pe.total_i <= (1i64 << 51) {
        consumer.on_s1_d09_ge10(used_mask | BIT_SUB);
    } else if C::S1_BATCH
        && !PRUNE_SCORE
        && pe.is_i64
        && pe.total_i <= -1
        && pe.total_i >= -(1i64 << 51)
    {
        consumer.on_s1_d09_le_neg1(used_mask | BIT_SUB);
    } else if !total_far_from_int {
        run_op_digits!(b'-', BIT_SUB, 11, 0i64, 9i64, |d| pe.apply_sub(d));
    }

    // Fractional-sum + integral-term (`1/2 + 3`): `*`, `%`, and (when
    // `last_factor_op != '/'`) `^` and `A` can never produce an integer!
    let skip_frac_sum_int_term = !pe.is_i64
        && pe.sum_before_term_f.abs() < 1e12
        && (pe.sum_before_term_f - pe.sum_before_term_f.round()).abs() > 1e-3
        && is_integer(pe.term_val_f)
        && pe.term_val_f.abs() < 1e12;

    // `*`: O(1) closed form for `d in 1..=9` when product strictly >= 10 or <= -1!
    if C::S1_BATCH
        && !PRUNE_SCORE
        && pe.is_i64
        && pe.term_val_i.unsigned_abs() <= (1u64 << 47)
        && pe.sum_before_term_i.unsigned_abs() <= (1u64 << 50)
    {
        let signed_term = pe.term_sign_i * pe.term_val_i;
        let op_mask = used_mask | BIT_MUL;
        if signed_term >= 10 && pe.sum_before_term_i >= 0 {
            let mut op_ge10 = 0u64;
            let mut op_le_neg1 = 0u64;
            emit_leaf_digit!(BIT_MUL, op_ge10, op_le_neg1, 0usize, pe.sum_before_term_i);
            finish_op_deferred!(BIT_MUL, 12, op_ge10, op_le_neg1);
            consumer.on_s1_d19_ge10(op_mask);
        } else if signed_term <= -10 && pe.sum_before_term_i <= 0 {
            let mut op_ge10 = 0u64;
            let mut op_le_neg1 = 0u64;
            emit_leaf_digit!(BIT_MUL, op_ge10, op_le_neg1, 0usize, pe.sum_before_term_i);
            finish_op_deferred!(BIT_MUL, 12, op_ge10, op_le_neg1);
            consumer.on_s1_d19_le_neg1(op_mask);
        } else {
            run_op_digits!(b'*', BIT_MUL, 12, 0i64, 9i64, |d| pe.apply_mul(d));
        }
    } else if !skip_frac_sum_int_term {
        run_op_digits!(b'*', BIT_MUL, 12, 0i64, 9i64, |d| pe.apply_mul(d));
    }

    // Non-integral term added to an integral sum can never become integral under
    // positive integer `/` or `%` (when `|term_val_f| < 1e12` and far from int).
    let skip_frac_div_rem = !pe.is_i64
        && is_integer(pe.sum_before_term_f)
        && pe.sum_before_term_f.abs() < 1e12
        && pe.term_val_f.abs() < 1e12
        && (pe.term_val_f - pe.term_val_f.round()).abs() > 1e-3;

    // `/`: unrolled compile-time constant divisors `1..=9` (reciprocal `imul`, zero `idiv`!).
    // Guarded by `|sb| < 2^45` so giant sums like `9^16 + 1/9` (which round to
    // an exact integer in IEEE 754 f64) fall through to `apply_div` -> f64.
    if pe.is_i64 && !PRUNE_SCORE && pe.sum_before_term_i.unsigned_abs() < (1u64 << 45) {
        if C::NEEDS_BYTES {
            params.expr[idx] = b'/';
        }
        let tv = pe.term_val_i;
        let sb = pe.sum_before_term_i;
        let ts = pe.term_sign_i;
        let mut op_ge10: u64 = 0;
        let mut op_le_neg1: u64 = 0;
        // D = 1 -> exact `pe.total_i`.
        emit_leaf_digit!(BIT_DIV, op_ge10, op_le_neg1, 1usize, pe.total_i);
        for_const_2_to_9!(D => {
            if tv % D == 0 {
                if let Some(val) = sb.checked_add(ts * (tv / D)) {
                    if val.unsigned_abs() <= (1u64 << 52) {
                        emit_leaf_digit!(BIT_DIV, op_ge10, op_le_neg1, D, val);
                    } else if let Some(v) = pe.apply_div(D) {
                        emit_leaf_digit!(BIT_DIV, op_ge10, op_le_neg1, D, v);
                    }
                }
            }
        });
        finish_op_deferred!(BIT_DIV, 13, op_ge10, op_le_neg1);
    } else if !skip_frac_div_rem {
        run_op_digits!(b'/', BIT_DIV, 13, 1i64, 9i64, |d| pe.apply_div(d));
    }

    // `%`: O(1) closed form when remainder bounds guarantee all 9 digits >= 10
    // or <= -1, else unrolled compile-time constant divisors `1..=9`!
    if pe.is_i64 && !PRUNE_SCORE {
        let tv = pe.term_val_i;
        let sb = pe.sum_before_term_i;
        let ts = pe.term_sign_i;
        let rem_bound = tv.unsigned_abs().min(8) as i64;
        let st_neg = (ts < 0) ^ (tv < 0);
        let min_v = if tv != 0 && st_neg {
            sb.saturating_sub(rem_bound)
        } else {
            sb
        };
        let max_v = if tv != 0 && !st_neg {
            sb.saturating_add(rem_bound)
        } else {
            sb
        };
        if C::S1_BATCH && sb.unsigned_abs() <= (1u64 << 51) && min_v >= 10 {
            consumer.on_s1_d19_ge10(used_mask | BIT_REM);
        } else if C::S1_BATCH && sb.unsigned_abs() <= (1u64 << 51) && max_v <= -1 {
            consumer.on_s1_d19_le_neg1(used_mask | BIT_REM);
        } else {
            if C::NEEDS_BYTES {
                params.expr[idx] = b'%';
            }
            let mut op_ge10: u64 = 0;
            let mut op_le_neg1: u64 = 0;
            // D = 1 -> `tv % 1 == 0`, so value is `sb`.
            emit_leaf_digit!(BIT_REM, op_ge10, op_le_neg1, 1usize, sb);
            for_const_2_to_9!(D => {
                if let Some(val) = sb.checked_add(ts * (tv % D)) {
                    if val.unsigned_abs() <= (1u64 << 52) {
                        emit_leaf_digit!(BIT_REM, op_ge10, op_le_neg1, D, val);
                    } else if let Some(v) = pe.apply_rem(D) {
                        emit_leaf_digit!(BIT_REM, op_ge10, op_le_neg1, D, v);
                    }
                }
            });
            finish_op_deferred!(BIT_REM, 14, op_ge10, op_le_neg1);
        }
    } else if !skip_frac_div_rem && !skip_frac_sum_int_term {
        run_op_digits!(b'%', BIT_REM, 14, 1i64, 9i64, |d| pe.apply_rem(d));
    }

    // `^`: O(1) closed forms + tight overflow-free loop + chained `a^(b^d)` fast path!
    if pe.can_pow_factor {
        if pe.is_i64 && !PRUNE_SCORE {
            let b0 = pe.last_factor_val_i;
            let op_mask = used_mask | BIT_POW;
            let simple_factor = pe.last_factor_op == 0
                || (pe.last_factor_op == b'*' && pe.term_before_factor_i != 0);

            if C::S1_BATCH && b0 == 1 && pe.total_i >= 10 {
                consumer.on_s1_d09_ge10(op_mask);
            } else if C::S1_BATCH && b0 == 1 && pe.total_i <= -1 {
                consumer.on_s1_d09_le_neg1(op_mask);
            } else if C::S1_BATCH
                && (10..=479_001_600).contains(&b0)
                && simple_factor
                && pe.sum_before_term_i.unsigned_abs() <= (1u64 << 50)
            {
                let eff_sign = pe.term_sign_i
                    * if pe.last_factor_op == b'*' {
                        pe.term_before_factor_i.signum()
                    } else {
                        1
                    };
                let v0 = pe.sum_before_term_i
                    + pe.term_sign_i
                        * if pe.last_factor_op == b'*' {
                            pe.term_before_factor_i
                        } else {
                            1
                        };
                if eff_sign > 0 && pe.sum_before_term_i >= 0 {
                    let mut op_ge10 = 0u64;
                    let mut op_le_neg1 = 0u64;
                    emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, 0usize, v0);
                    finish_op_deferred!(BIT_POW, 15, op_ge10, op_le_neg1);
                    consumer.on_s1_d19_ge10(op_mask);
                } else if eff_sign < 0 && pe.sum_before_term_i <= 0 {
                    let mut op_ge10 = 0u64;
                    let mut op_le_neg1 = 0u64;
                    emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, 0usize, v0);
                    finish_op_deferred!(BIT_POW, 15, op_ge10, op_le_neg1);
                    consumer.on_s1_d19_le_neg1(op_mask);
                } else {
                    if C::NEEDS_BYTES {
                        params.expr[idx] = b'^';
                    }
                    let mut op_ge10: u64 = 0;
                    let mut op_le_neg1: u64 = 0;
                    emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, 0usize, v0);
                    let mut pow_acc: i64 = 1;
                    let mut in_i64 = true;
                    for d in 1u32..=9 {
                        let val_opt = if in_i64 {
                            if let Some(next) = pow_acc.checked_mul(b0) {
                                if next.unsigned_abs() <= (1u64 << 52) {
                                    pow_acc = next;
                                    let t = if pe.last_factor_op == b'*' {
                                        pe.term_before_factor_i.checked_mul(pow_acc)
                                    } else {
                                        Some(pow_acc)
                                    };
                                    t.filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                        .and_then(|tv| {
                                            pe.sum_before_term_i.checked_add(pe.term_sign_i * tv)
                                        })
                                        .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                        .or_else(|| {
                                            in_i64 = false;
                                            Some(if eff_sign > 0 { 1000 } else { -1000 })
                                        })
                                } else {
                                    in_i64 = false;
                                    Some(if eff_sign > 0 { 1000 } else { -1000 })
                                }
                            } else {
                                in_i64 = false;
                                Some(if eff_sign > 0 { 1000 } else { -1000 })
                            }
                        } else {
                            Some(if eff_sign > 0 { 1000 } else { -1000 })
                        };
                        if let Some(val) = val_opt {
                            emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, d, val);
                        }
                    }
                    finish_op_deferred!(BIT_POW, 15, op_ge10, op_le_neg1);
                }
            } else if pe.last_factor_op == 0
                && b0.unsigned_abs() <= 30
                && pe.sum_before_term_i.unsigned_abs() <= (1u64 << 48)
            {
                // Overflow-free tight loop for `|b0| <= 30` (`30^9 = 1.97e13 << 2^52`)!
                if C::NEEDS_BYTES {
                    params.expr[idx] = b'^';
                }
                let sb = pe.sum_before_term_i;
                let ts = pe.term_sign_i;
                let mut op_ge10: u64 = 0;
                let mut op_le_neg1: u64 = 0;
                let mut pow_acc: i64 = 1;
                emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, 0usize, sb + ts);
                for d in 1usize..=9 {
                    pow_acc *= b0;
                    emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, d, sb + ts * pow_acc);
                }
                finish_op_deferred!(BIT_POW, 15, op_ge10, op_le_neg1);
            } else {
                if C::NEEDS_BYTES {
                    params.expr[idx] = b'^';
                }
                let mut op_ge10: u64 = 0;
                let mut op_le_neg1: u64 = 0;
                let mut pow_acc: i64 = 1;
                let mut in_i64 = true;
                for d in 0u32..=9 {
                    let val_opt = if d == 0 {
                        match pe.last_factor_op {
                            0 => pe
                                .sum_before_term_i
                                .checked_add(pe.term_sign_i)
                                .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                .or_else(|| pe.apply_pow_digit(0)),
                            b'*' => pe
                                .sum_before_term_i
                                .checked_add(pe.term_sign_i * pe.term_before_factor_i)
                                .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                .or_else(|| pe.apply_pow_digit(0)),
                            b'%' => Some(pe.sum_before_term_i),
                            _ => pe.apply_pow_digit(0),
                        }
                    } else if in_i64 {
                        if let Some(next) = pow_acc.checked_mul(b0) {
                            if next.unsigned_abs() <= (1u64 << 52) {
                                pow_acc = next;
                                match pe.last_factor_op {
                                    0 => pe
                                        .sum_before_term_i
                                        .checked_add(pe.term_sign_i * pow_acc)
                                        .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                        .or_else(|| pe.apply_pow_digit(d)),
                                    b'*' => pe
                                        .term_before_factor_i
                                        .checked_mul(pow_acc)
                                        .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                        .and_then(|t| {
                                            pe.sum_before_term_i.checked_add(pe.term_sign_i * t)
                                        })
                                        .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                        .or_else(|| pe.apply_pow_digit(d)),
                                    b'%' => {
                                        if pow_acc == 0 {
                                            None
                                        } else {
                                            pe.sum_before_term_i
                                                .checked_add(
                                                    pe.term_sign_i
                                                        * (pe.term_before_factor_i % pow_acc),
                                                )
                                                .filter(|v| v.unsigned_abs() <= (1u64 << 52))
                                                .or_else(|| pe.apply_pow_digit(d))
                                        }
                                    }
                                    _ => pe.apply_pow_digit(d),
                                }
                            } else {
                                in_i64 = false;
                                pe.apply_pow_digit(d)
                            }
                        } else {
                            in_i64 = false;
                            pe.apply_pow_digit(d)
                        }
                    } else {
                        pe.apply_pow_digit(d)
                    };
                    if let Some(val) = val_opt {
                        emit_leaf_digit!(BIT_POW, op_ge10, op_le_neg1, d, val);
                    }
                }
                finish_op_deferred!(BIT_POW, 15, op_ge10, op_le_neg1);
            }
        } else if !(skip_frac_sum_int_term
            && pe.last_factor_op != b'/'
            && pe.last_factor_val_f.abs() <= 9.0
            && pe.term_before_factor_f.abs() <= 1000.0)
        {
            run_op_digits!(b'^', BIT_POW, 15, 0u32, 9u32, |d| pe.apply_pow_digit(d));
        }
    } else if pe.has_single_pow && pe.is_i64 {
        run_op_digits!(b'^', BIT_POW, 15, 0u32, 9u32, |d| pe
            .apply_chained_pow_digit(d));
    } else {
        eval_fallback_single_op_digits::<CLOSE_PAREN, C>(
            params, idx, b'^', BIT_POW, used_mask, 9, consumer,
        );
    }

    if allow_perm {
        if pe.can_perm_factor {
            if !(skip_frac_sum_int_term && pe.last_factor_op != b'/') {
                let max_d = (pe.last_factor_val_i.clamp(0, 9)) as usize;
                run_op_digits!(b'A', BIT_PERM, 23, 0usize, max_d, |d| pe
                    .apply_perm_digit(d));
            }
        } else {
            let max_d = if (base_mask & BIT_PERM) == 0 {
                num_val.min(9)
            } else {
                9
            };
            eval_fallback_single_op_digits::<CLOSE_PAREN, C>(
                params, idx, b'A', BIT_PERM, used_mask, max_d, consumer,
            );
        }
    }

    if C::S1_BATCH && !PRUNE_SCORE {
        consumer.s1_flush_prefix(used_mask, prefix_ge10, prefix_le_neg1);
    }
}

/// Evaluate `<op><10..=30>` and `<op><0!..=9!>` completions at `rem == 3 && pd == 0`
/// from a single `PartialEval` of `params.expr[..idx]`.
/// Kept `#[inline(never)]` so `enum_exprs_rec` stays compact (< 4 KiB) in L1i.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn run_partial_op_two_char_rhs<const PRUNE_SCORE: bool, C: ExprConsumer>(
    params: &mut EnumParams<'_>,
    idx: usize,
    pe: &crate::evaluator::PartialEval,
    allow_perm: bool,
    num_val: u8,
    used_mask: u32,
    cur_w: f64,
    rank_used: u32,
    consumer: &mut C,
) {
    let target_len = params.target_len;
    let mut prefix_ge10: u64 = 0;
    let mut prefix_le_neg1: u64 = 0;

    macro_rules! run_op_2digit_and_fact {
        ($op_byte:expr, $op_bit:expr, $op_idx:expr, $s1_2d_mode:expr, $s1_fact_mode:expr, $eval_fn:expr) => {{
            let op_mask = used_mask | $op_bit;
            let (op_ok, op_w, op_rm) = if PRUNE_SCORE {
                if let Some(ref pruner) = params.pruner {
                    let rbit = pruner.model.rank_bit[$op_idx];
                    let nw = if (rank_used & rbit) == 0 {
                        cur_w + pruner.model.weights[$op_idx]
                    } else {
                        cur_w
                    };
                    (
                        pruner.can_beat(nw, rank_used | rbit, 2),
                        nw,
                        rank_used | rbit,
                    )
                } else {
                    (true, 0.0, 0)
                }
            } else {
                (true, 0.0, 0)
            };

            if op_ok {
                if C::NEEDS_BYTES {
                    params.expr[idx] = $op_byte;
                }
                let mut op_ge10: u64 = 0;
                let mut op_le_neg1: u64 = 0;
                // Part A: two-digit operands 10..=30
                match $s1_2d_mode {
                    1 => consumer.on_s1_two_digit_ge10(op_mask),
                    -1 => consumer.on_s1_two_digit_le_neg1(op_mask),
                    _ => {
                        for (k, &(hi_b, lo_b, dmask)) in TWO_DIGIT_INFO.iter().enumerate() {
                            let n = (10 + k) as i64;
                            if PRUNE_SCORE {
                                if let Some(ref pruner) = params.pruner {
                                    let hi_i = (hi_b - b'0') as usize;
                                    let lo_i = (lo_b - b'0') as usize;
                                    let b1 = pruner.model.rank_bit[hi_i];
                                    let mut lw = if (op_rm & b1) == 0 {
                                        op_w + pruner.model.weights[hi_i]
                                    } else {
                                        op_w
                                    };
                                    let rm1 = op_rm | b1;
                                    let b2 = pruner.model.rank_bit[lo_i];
                                    if (rm1 & b2) == 0 {
                                        lw += pruner.model.weights[lo_i];
                                    }
                                    if !pruner.can_beat(lw, rm1 | b2, 0) {
                                        continue;
                                    }
                                }
                            }
                            if let Some(val) = ($eval_fn)(n) {
                                if C::S1_BATCH && !PRUNE_SCORE {
                                    consumer.s1_record_extra(
                                        used_mask,
                                        $op_bit,
                                        dmask,
                                        val,
                                        &mut op_ge10,
                                        &mut op_le_neg1,
                                    );
                                } else {
                                    if C::NEEDS_BYTES {
                                        params.expr[idx + 1] = hi_b;
                                        params.expr[idx + 2] = lo_b;
                                    }
                                    let slice = &params.expr[..target_len];
                                    consumer.on_expr(
                                        slice,
                                        val,
                                        op_mask | dmask,
                                        params.pruner.as_mut(),
                                    );
                                }
                            }
                        }
                    }
                }

                // Part B: single-digit factorials 0!..=9!
                let fact_mask = op_mask | BIT_FACT;
                match $s1_fact_mode {
                    1 => consumer.on_s1_d09_ge10(fact_mask),
                    -1 => consumer.on_s1_d09_le_neg1(fact_mask),
                    _ => {
                        let (fact_ok, fw, frm) = if PRUNE_SCORE {
                            if let Some(ref pruner) = params.pruner {
                                let fbit = pruner.model.rank_bit[19];
                                let nw = if (op_rm & fbit) == 0 {
                                    op_w + pruner.model.weights[19]
                                } else {
                                    op_w
                                };
                                (pruner.can_beat(nw, op_rm | fbit, 1), nw, op_rm | fbit)
                            } else {
                                (true, 0.0, 0)
                            }
                        } else {
                            (true, 0.0, 0)
                        };
                        if fact_ok {
                            if C::NEEDS_BYTES {
                                params.expr[idx + 2] = b'!';
                            }
                            for d in 0usize..=9 {
                                if PRUNE_SCORE {
                                    if let Some(ref pruner) = params.pruner {
                                        let dbit = pruner.model.rank_bit[d];
                                        let lw = if (frm & dbit) == 0 {
                                            fw + pruner.model.weights[d]
                                        } else {
                                            fw
                                        };
                                        if !pruner.can_beat(lw, frm | dbit, 0) {
                                            continue;
                                        }
                                    }
                                }
                                let fv = FACTORIAL_LUT[d] as i64;
                                if let Some(val) = ($eval_fn)(fv) {
                                    if C::S1_BATCH && !PRUNE_SCORE {
                                        consumer.s1_record_extra(
                                            used_mask,
                                            $op_bit,
                                            BIT_FACT | (1u32 << d),
                                            val,
                                            &mut op_ge10,
                                            &mut op_le_neg1,
                                        );
                                    } else {
                                        if C::NEEDS_BYTES {
                                            params.expr[idx + 1] = b'0' + (d as u8);
                                        }
                                        let leaf_mask = fact_mask | (1u32 << d);
                                        let slice = &params.expr[..target_len];
                                        consumer.on_expr(
                                            slice,
                                            val,
                                            leaf_mask,
                                            params.pruner.as_mut(),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                if C::S1_BATCH && !PRUNE_SCORE && (op_ge10 != 0 || op_le_neg1 != 0) {
                    if (used_mask & $op_bit) == 0 {
                        consumer.s1_add_op_deferred($op_idx, op_ge10, op_le_neg1);
                    }
                    prefix_ge10 += op_ge10;
                    prefix_le_neg1 += op_le_neg1;
                }
            }
        }};
    }

    let total_far_from_int =
        !pe.is_i64 && pe.total_f.abs() < 1e12 && (pe.total_f - pe.total_f.round()).abs() > 1e-3;

    let (add_2d, add_fact): (i8, i8) =
        if C::S1_BATCH && !PRUNE_SCORE && pe.is_i64 && pe.total_i.unsigned_abs() <= (1u64 << 50) {
            let m2d = if pe.total_i >= 0 {
                1
            } else if pe.total_i <= -31 {
                -1
            } else {
                0
            };
            let mf = if pe.total_i >= 9 {
                1
            } else if pe.total_i <= -362881 {
                -1
            } else {
                0
            };
            (m2d, mf)
        } else {
            (0, 0)
        };
    if !total_far_from_int {
        run_op_2digit_and_fact!(b'+', BIT_ADD, 10, add_2d, add_fact, |n| pe.apply_add(n));
    }

    let (sub_2d, sub_fact): (i8, i8) =
        if C::S1_BATCH && !PRUNE_SCORE && pe.is_i64 && pe.total_i.unsigned_abs() <= (1u64 << 50) {
            let m2d = if pe.total_i >= 40 {
                1
            } else if pe.total_i <= 9 {
                -1
            } else {
                0
            };
            let mf = if pe.total_i >= 362890 {
                1
            } else if pe.total_i <= 0 {
                -1
            } else {
                0
            };
            (m2d, mf)
        } else {
            (0, 0)
        };
    if !total_far_from_int {
        run_op_2digit_and_fact!(b'-', BIT_SUB, 11, sub_2d, sub_fact, |n| pe.apply_sub(n));
    }

    let (mul_2d, mul_fact): (i8, i8) = if C::S1_BATCH
        && !PRUNE_SCORE
        && pe.is_i64
        && pe.term_val_i.unsigned_abs() <= (1u64 << 32)
        && pe.sum_before_term_i.unsigned_abs() <= (1u64 << 50)
    {
        let st = pe.term_sign_i * pe.term_val_i;
        let m2d = if st >= 1 && pe.sum_before_term_i >= 0 {
            1
        } else if st <= -1 && pe.sum_before_term_i <= 0 {
            -1
        } else {
            0
        };
        let mf = if st >= 10 && pe.sum_before_term_i >= 0 {
            1
        } else if st <= -10 && pe.sum_before_term_i <= 0 {
            -1
        } else {
            0
        };
        (m2d, mf)
    } else {
        (0, 0)
    };
    run_op_2digit_and_fact!(b'*', BIT_MUL, 12, mul_2d, mul_fact, |n| pe.apply_mul(n));

    let skip_frac_div_rem = !pe.is_i64
        && is_integer(pe.sum_before_term_f)
        && pe.sum_before_term_f.abs() < 1e12
        && pe.term_val_f.abs() < 1e12
        && (pe.term_val_f - pe.term_val_f.round()).abs() > 1e-3;

    if !skip_frac_div_rem {
        run_op_2digit_and_fact!(b'/', BIT_DIV, 13, 0i8, 0i8, |n| pe.apply_div(n));
    }

    // `%` O(1) closed form for `10..=30` (remainder bound <= min(|tv|, 29)) and `0!..=9!`.
    if !skip_frac_div_rem {
        let (rem_2d, rem_fact): (i8, i8) = if C::S1_BATCH
            && !PRUNE_SCORE
            && pe.is_i64
            && pe.sum_before_term_i.unsigned_abs() <= (1u64 << 50)
        {
            let tv = pe.term_val_i;
            let sb = pe.sum_before_term_i;
            let ts = pe.term_sign_i;
            let st_neg = (ts < 0) ^ (tv < 0);
            let rb29 = tv.unsigned_abs().min(29) as i64;
            let min2d = if tv != 0 && st_neg {
                sb.saturating_sub(rb29)
            } else {
                sb
            };
            let max2d = if tv != 0 && !st_neg {
                sb.saturating_add(rb29)
            } else {
                sb
            };
            let m2d = if min2d >= 10 {
                1
            } else if max2d <= -1 {
                -1
            } else {
                0
            };
            let rb_f = tv.unsigned_abs().min(362879) as i64;
            let minf = if tv != 0 && st_neg {
                sb.saturating_sub(rb_f)
            } else {
                sb
            };
            let maxf = if tv != 0 && !st_neg {
                sb.saturating_add(rb_f)
            } else {
                sb
            };
            let mf = if minf >= 10 {
                1
            } else if maxf <= -1 {
                -1
            } else {
                0
            };
            (m2d, mf)
        } else {
            (0, 0)
        };
        run_op_2digit_and_fact!(b'%', BIT_REM, 14, rem_2d, rem_fact, |n| pe.apply_rem(n));
    }

    // `^`: O(1) closed form for `b0 >= 2` under `10..=30` (eliminates 21 libm
    // `pow()` calls per prefix!), plus fast skip for `d! >= 720`!
    if pe.can_pow_factor {
        let pow_2d: i8 = if C::S1_BATCH
            && !PRUNE_SCORE
            && pe.is_i64
            && pe.last_factor_val_i >= 2
            && pe.last_factor_val_i <= 479_001_600
            && (pe.last_factor_op == 0
                || (pe.last_factor_op == b'*' && pe.term_before_factor_i != 0))
        {
            // Since `2 <= b0 <= 12!` and `10 <= n <= 30`, `b0^n` is always finite
            // (`(12!)^30 ≈ 1e260 < 1.8e308`) and `>= 1024`.
            let eff_sign = pe.term_sign_i
                * if pe.last_factor_op == b'*' {
                    pe.term_before_factor_i.signum()
                } else {
                    1
                };
            if eff_sign > 0 && pe.sum_before_term_i >= -1000 {
                1
            } else if eff_sign < 0 && pe.sum_before_term_i <= 1000 {
                -1
            } else {
                0
            }
        } else {
            0
        };
        run_op_2digit_and_fact!(b'^', BIT_POW, 15, pow_2d, 0i8, |n| pe
            .apply_pow_digit(n as u32));
    } else if pe.has_single_pow && pe.is_i64 {
        run_op_2digit_and_fact!(b'^', BIT_POW, 15, 0i8, 0i8, |n| pe
            .apply_chained_pow_digit(n as u32));
    } else {
        eval_fallback_two_char_pow_perm(params, idx, true, false, num_val, used_mask, consumer);
    }

    if allow_perm {
        let op_mask = used_mask | BIT_PERM;
        if pe.can_perm_factor {
            let m = pe.last_factor_val_i;
            if m == 10 {
                if let Some(val) = pe.apply_perm_digit(10) {
                    if C::NEEDS_BYTES {
                        params.expr[idx] = b'A';
                        params.expr[idx + 1] = b'1';
                        params.expr[idx + 2] = b'0';
                    }
                    let slice = &params.expr[..target_len];
                    consumer.on_expr(
                        slice,
                        val,
                        op_mask | (1u32 << 1) | 1u32,
                        params.pruner.as_mut(),
                    );
                }
            }
            if (1..=10).contains(&m) {
                let fmask = op_mask | BIT_FACT;
                if C::NEEDS_BYTES {
                    params.expr[idx] = b'A';
                    params.expr[idx + 2] = b'!';
                }
                for (d, &fact) in FACTORIAL_LUT.iter().enumerate().take(4) {
                    let r = fact as usize;
                    if r <= m as usize {
                        if let Some(val) = pe.apply_perm_digit(r) {
                            if C::NEEDS_BYTES {
                                params.expr[idx + 1] = b'0' + (d as u8);
                            }
                            let slice = &params.expr[..target_len];
                            consumer.on_expr(
                                slice,
                                val,
                                fmask | (1u32 << d),
                                params.pruner.as_mut(),
                            );
                        }
                    }
                }
            }
        } else {
            eval_fallback_two_char_pow_perm(params, idx, false, true, num_val, used_mask, consumer);
        }
    }

    if C::S1_BATCH && !PRUNE_SCORE {
        consumer.s1_flush_prefix(used_mask, prefix_ge10, prefix_le_neg1);
    }
}

#[allow(clippy::too_many_arguments)]
fn enum_exprs_rec<const PRUNE_SCORE: bool, C: ExprConsumer>(
    params: &mut EnumParams<'_>,
    idx: usize,
    prev: GenPrev,
    prev_char: u8,
    num_val: u8,
    prev_a_lhs: u8,
    pd: u8,
    used_mask: u32,
    cur_w: f64,
    rank_used: u32,
    consumer: &mut C,
) {
    let target_len = params.target_len;
    let rem = target_len - idx;

    if rem == 0 {
        let slice = &params.expr[..target_len];
        let has_floor = (used_mask & BIT_OPEN_FLOOR) != 0;
        let has_div = (used_mask & BIT_DIV) != 0;
        if let Some(val) = evaluate_solver_int_known(slice, has_floor, has_div) {
            consumer.on_expr(slice, val, used_mask, params.pruner.as_mut());
        }
        return;
    }

    if PRUNE_SCORE {
        if let Some(ref pruner) = params.pruner {
            if !pruner.can_beat(cur_w, rank_used, rem) {
                return;
            }
        }
    }

    let pd_u = pd as usize;

    // Fast path 1: when outside floor and `rem == pd > 0`, immediately close
    // all `pd` open parentheses without further recursion.
    if !matches!(
        prev,
        GenPrev::FloorOpen | GenPrev::FloorNum | GenPrev::FloorSlash | GenPrev::FloorDen
    ) && pd_u > 0
        && rem == pd_u
    {
        if matches!(
            prev,
            GenPrev::Dig | GenPrev::CloseParen | GenPrev::CloseFloor | GenPrev::Fact
        ) {
            let next_mask = used_mask | BIT_CLOSE_PAREN;
            if PRUNE_SCORE {
                if let Some(ref pruner) = params.pruner {
                    let bit = pruner.model.rank_bit[18];
                    let nw = if (rank_used & bit) == 0 {
                        cur_w + pruner.model.weights[18]
                    } else {
                        cur_w
                    };
                    if !pruner.can_beat(nw, rank_used | bit, 0) {
                        return;
                    }
                }
            }
            for k in idx..target_len {
                params.expr[k] = b')';
            }
            let slice = &params.expr[..target_len];
            let has_floor = (next_mask & BIT_OPEN_FLOOR) != 0;
            let has_div = (next_mask & BIT_DIV) != 0;
            if let Some(val) = evaluate_solver_int_known(slice, has_floor, has_div) {
                consumer.on_expr(slice, val, next_mask, params.pruner.as_mut());
            }
        }
        return;
    }

    // Fast path 2: `rem == 2 && pd == 0` balanced floor-free prefix.
    if rem == 2
        && pd == 0
        && (used_mask & BIT_OPEN_FLOOR) == 0
        && matches!(prev, GenPrev::Dig | GenPrev::CloseParen | GenPrev::Fact)
    {
        let allow_perm = prev == GenPrev::Dig && num_val <= 10;

        // 2a: Two-digit factorial endings `10!`, `11!`, `12!`.
        if prev == GenPrev::Dig && num_val == 1 {
            params.expr[idx + 1] = b'!';
            let has_div = (used_mask & BIT_DIV) != 0;
            for d in 0u8..=2 {
                params.expr[idx] = b'0' + d;
                let leaf_mask = used_mask | (1u32 << d) | BIT_FACT;
                if PRUNE_SCORE {
                    if let Some(ref pruner) = params.pruner {
                        let (lw, lrm) = pruner.model.eval_mask(leaf_mask);
                        if !pruner.can_beat(lw, lrm, 0) {
                            continue;
                        }
                    }
                }
                let slice = &params.expr[..target_len];
                if let Some(val) = evaluate_solver_int_known(slice, false, has_div) {
                    consumer.on_expr(slice, val, leaf_mask, params.pruner.as_mut());
                }
            }
        }

        // 2b: `<prefix><op><digit>` for `op in + - * / % ^ A`.
        if let Some(pe) = eval_solver_partial(&params.expr[..idx]) {
            run_partial_op_single_digit::<PRUNE_SCORE, false, C>(
                params, idx, &pe, allow_perm, num_val, used_mask, cur_w, rank_used, consumer,
            );
        } else if ((used_mask & (BIT_DIV | BIT_REM)) != 0
            && matches!(params.expr[idx - 1], b'0' | b')'))
            || (used_mask & BIT_POW) != 0
        {
            // Invalid prefix (`1/0`, `1/(0)`, `0^(1-2)`): only `^` or `A` can rescue it.
            eval_fallback_single_op_digits::<false, C>(
                params, idx, b'^', BIT_POW, used_mask, 9, consumer,
            );
            if allow_perm {
                let max_d = if (used_mask & BIT_PERM) == 0 {
                    num_val.min(9)
                } else {
                    9
                };
                eval_fallback_single_op_digits::<false, C>(
                    params, idx, b'A', BIT_PERM, used_mask, max_d, consumer,
                );
            }
        }
        return;
    }

    // Fast path 3: `rem == 3 && pd == 0` balanced floor-free prefix.
    // Handles all `<op><10..=30>` and `<op><0!..=9!>` completions (~180 leaves!)
    // from ONE `eval_solver_partial`, and recurses only for digit-continuation / `!`.
    if rem == 3
        && pd == 0
        && (used_mask & BIT_OPEN_FLOOR) == 0
        && matches!(prev, GenPrev::Dig | GenPrev::CloseParen | GenPrev::Fact)
    {
        // 3a: digit continuation & `!` (small subset, falls straight into Fast Path 2).
        if prev == GenPrev::Dig {
            if num_val == 1 || num_val == 2 {
                for d in 0u8..=9 {
                    let ch = b'0' + d;
                    let ch_idx = d as usize;
                    let (nw, nrm) = if PRUNE_SCORE {
                        if let Some(ref pruner) = params.pruner {
                            let rbit = pruner.model.rank_bit[ch_idx];
                            let w = if (rank_used & rbit) == 0 {
                                cur_w + pruner.model.weights[ch_idx]
                            } else {
                                cur_w
                            };
                            if !pruner.can_beat(w, rank_used | rbit, 2) {
                                continue;
                            }
                            (w, rank_used | rbit)
                        } else {
                            (0.0, 0)
                        }
                    } else {
                        (0.0, 0)
                    };
                    params.expr[idx] = ch;
                    enum_exprs_rec::<PRUNE_SCORE, C>(
                        params,
                        idx + 1,
                        GenPrev::Dig,
                        ch,
                        num_val * 10 + d,
                        0,
                        0,
                        used_mask | (1u32 << ch_idx),
                        nw,
                        nrm,
                        consumer,
                    );
                }
            } else if num_val == 3 {
                let (ok, nw, nrm) = if PRUNE_SCORE {
                    if let Some(ref pruner) = params.pruner {
                        let rbit = pruner.model.rank_bit[0];
                        let w = if (rank_used & rbit) == 0 {
                            cur_w + pruner.model.weights[0]
                        } else {
                            cur_w
                        };
                        (pruner.can_beat(w, rank_used | rbit, 2), w, rank_used | rbit)
                    } else {
                        (true, 0.0, 0)
                    }
                } else {
                    (true, 0.0, 0)
                };
                if ok {
                    params.expr[idx] = b'0';
                    enum_exprs_rec::<PRUNE_SCORE, C>(
                        params,
                        idx + 1,
                        GenPrev::Dig,
                        b'0',
                        30,
                        0,
                        0,
                        used_mask | 1u32,
                        nw,
                        nrm,
                        consumer,
                    );
                }
            }
            if num_val <= 12 {
                let (ok, nw, nrm) = if PRUNE_SCORE {
                    if let Some(ref pruner) = params.pruner {
                        let rbit = pruner.model.rank_bit[19];
                        let w = if (rank_used & rbit) == 0 {
                            cur_w + pruner.model.weights[19]
                        } else {
                            cur_w
                        };
                        (pruner.can_beat(w, rank_used | rbit, 2), w, rank_used | rbit)
                    } else {
                        (true, 0.0, 0)
                    }
                } else {
                    (true, 0.0, 0)
                };
                if ok {
                    params.expr[idx] = b'!';
                    enum_exprs_rec::<PRUNE_SCORE, C>(
                        params,
                        idx + 1,
                        GenPrev::Fact,
                        b'!',
                        0,
                        0,
                        0,
                        used_mask | BIT_FACT,
                        nw,
                        nrm,
                        consumer,
                    );
                }
            }
        }

        // 3b: `<prefix><op><10..=30>` and `<prefix><op><0!..=9!>`.
        let allow_perm = prev == GenPrev::Dig && num_val <= 10;
        if let Some(pe) = eval_solver_partial(&params.expr[..idx]) {
            run_partial_op_two_char_rhs::<PRUNE_SCORE, C>(
                params, idx, &pe, allow_perm, num_val, used_mask, cur_w, rank_used, consumer,
            );
        } else if ((used_mask & (BIT_DIV | BIT_REM)) != 0
            && matches!(params.expr[idx - 1], b'0' | b')'))
            || (used_mask & BIT_POW) != 0
        {
            eval_fallback_two_char_pow_perm(
                params, idx, true, allow_perm, num_val, used_mask, consumer,
            );
        }
        return;
    }

    // Fast path 4: `rem == 3 && pd == 1` wrapped in an outer `(...)` (`expr[0] == b'('`).
    // Evaluates `(<inner><op><d>)` in O(1) via `eval_solver_partial(&expr[1..idx])`!
    if rem == 3
        && pd == 1
        && idx >= 2
        && params.expr[0] == b'('
        && (used_mask & BIT_OPEN_FLOOR) == 0
        && matches!(prev, GenPrev::Dig | GenPrev::CloseParen | GenPrev::Fact)
    {
        if let Some(pe) = eval_solver_partial(&params.expr[1..idx]) {
            // First handle `)` at `idx` (which drops to `rem == 2, pd == 0` -> Fast Path 2!).
            {
                let (ok, nw, nrm) = if PRUNE_SCORE {
                    if let Some(ref pruner) = params.pruner {
                        let rbit = pruner.model.rank_bit[18];
                        let w = if (rank_used & rbit) == 0 {
                            cur_w + pruner.model.weights[18]
                        } else {
                            cur_w
                        };
                        (pruner.can_beat(w, rank_used | rbit, 2), w, rank_used | rbit)
                    } else {
                        (true, 0.0, 0)
                    }
                } else {
                    (true, 0.0, 0)
                };
                if ok {
                    params.expr[idx] = b')';
                    enum_exprs_rec::<PRUNE_SCORE, C>(
                        params,
                        idx + 1,
                        GenPrev::CloseParen,
                        b')',
                        0,
                        0,
                        0,
                        used_mask | BIT_CLOSE_PAREN,
                        nw,
                        nrm,
                        consumer,
                    );
                }
            }
            // Handle digit continuation / `!` when `prev == Dig`.
            if prev == GenPrev::Dig {
                if num_val == 1 || num_val == 2 {
                    for d in 0u8..=9 {
                        let ch = b'0' + d;
                        params.expr[idx] = ch;
                        let (ok, nw, nrm) = if PRUNE_SCORE {
                            if let Some(ref pruner) = params.pruner {
                                let rbit = pruner.model.rank_bit[d as usize];
                                let w = if (rank_used & rbit) == 0 {
                                    cur_w + pruner.model.weights[d as usize]
                                } else {
                                    cur_w
                                };
                                (pruner.can_beat(w, rank_used | rbit, 2), w, rank_used | rbit)
                            } else {
                                (true, 0.0, 0)
                            }
                        } else {
                            (true, 0.0, 0)
                        };
                        if ok {
                            enum_exprs_rec::<PRUNE_SCORE, C>(
                                params,
                                idx + 1,
                                GenPrev::Dig,
                                ch,
                                num_val * 10 + d,
                                0,
                                1,
                                used_mask | (1u32 << d),
                                nw,
                                nrm,
                                consumer,
                            );
                        }
                    }
                } else if num_val == 3 {
                    params.expr[idx] = b'0';
                    let (ok, nw, nrm) = if PRUNE_SCORE {
                        if let Some(ref pruner) = params.pruner {
                            let rbit = pruner.model.rank_bit[0];
                            let w = if (rank_used & rbit) == 0 {
                                cur_w + pruner.model.weights[0]
                            } else {
                                cur_w
                            };
                            (pruner.can_beat(w, rank_used | rbit, 2), w, rank_used | rbit)
                        } else {
                            (true, 0.0, 0)
                        }
                    } else {
                        (true, 0.0, 0)
                    };
                    if ok {
                        enum_exprs_rec::<PRUNE_SCORE, C>(
                            params,
                            idx + 1,
                            GenPrev::Dig,
                            b'0',
                            30,
                            0,
                            1,
                            used_mask | 1u32,
                            nw,
                            nrm,
                            consumer,
                        );
                    }
                }
                if num_val <= 12 {
                    params.expr[idx] = b'!';
                    let (ok, nw, nrm) = if PRUNE_SCORE {
                        if let Some(ref pruner) = params.pruner {
                            let rbit = pruner.model.rank_bit[19];
                            let w = if (rank_used & rbit) == 0 {
                                cur_w + pruner.model.weights[19]
                            } else {
                                cur_w
                            };
                            (pruner.can_beat(w, rank_used | rbit, 2), w, rank_used | rbit)
                        } else {
                            (true, 0.0, 0)
                        }
                    } else {
                        (true, 0.0, 0)
                    };
                    if ok {
                        enum_exprs_rec::<PRUNE_SCORE, C>(
                            params,
                            idx + 1,
                            GenPrev::Fact,
                            b'!',
                            0,
                            0,
                            1,
                            used_mask | BIT_FACT,
                            nw,
                            nrm,
                            consumer,
                        );
                    }
                }
            }
            // Now fast-path all `(<inner><op><d>)`!
            let allow_perm = prev == GenPrev::Dig && num_val <= 10;
            run_partial_op_single_digit::<PRUNE_SCORE, true, C>(
                params, idx, &pe, allow_perm, num_val, used_mask, cur_w, rank_used, consumer,
            );
            return;
        }
    }

    let mut cands = [0u8; CHARSET_LEN];
    let n = fill_gen_candidates(prev, prev_char, num_val, prev_a_lhs, pd_u, rem, &mut cands);

    for &ch in &cands[..n] {
        let ch_idx = idx_of(ch);
        let (next_w, next_rm) = if PRUNE_SCORE {
            if let Some(ref pruner) = params.pruner {
                let rbit = pruner.model.rank_bit[ch_idx];
                let nw = if (rank_used & rbit) == 0 {
                    cur_w + pruner.model.weights[ch_idx]
                } else {
                    cur_w
                };
                if !pruner.can_beat(nw, rank_used | rbit, rem - 1) {
                    continue;
                }
                (nw, rank_used | rbit)
            } else {
                (0.0, 0)
            }
        } else {
            (0.0, 0)
        };

        params.expr[idx] = ch;
        let (next_prev, next_num, next_a_lhs, next_pd) =
            step_gen_state(prev, num_val, ch, pd, used_mask);
        let next_mask = used_mask | (1u32 << ch_idx);
        enum_exprs_rec::<PRUNE_SCORE, C>(
            params,
            idx + 1,
            next_prev,
            ch,
            next_num,
            next_a_lhs,
            next_pd,
            next_mask,
            next_w,
            next_rm,
            consumer,
        );
    }
}

// ===========================================================================
// Small Tables (lengths 1 ..= half, where half <= 5)
// ===========================================================================

#[derive(Clone)]
struct SmallExpr {
    val: i64,
    mask: u32,
    len: u8,
    bytes: [u8; 8],
}

#[derive(Clone, Copy)]
struct CompactCounts {
    total: u32,
    char_counts: [u32; CHARSET_LEN],
}

impl CompactCounts {
    const ZERO: Self = Self {
        total: 0,
        char_counts: [0; CHARSET_LEN],
    };
}

struct ValueCountTable {
    vals: Vec<i64>,
    counts: Vec<CompactCounts>,
    lut: [u16; LUT_LEN],
}

impl ValueCountTable {
    fn build_rhs_prefix(sorted_rhs: &[SmallExpr]) -> Self {
        let mut vals = Vec::new();
        let mut counts = Vec::new();
        let mut acc = CompactCounts::ZERO;
        counts.push(acc);

        let mut i = 0;
        while i < sorted_rhs.len() {
            let v = sorted_rhs[i].val;
            vals.push(v);
            while i < sorted_rhs.len() && sorted_rhs[i].val == v {
                acc.total += 1;
                let mut m = sorted_rhs[i].mask;
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    acc.char_counts[bit] += 1;
                    m &= m - 1;
                }
                i += 1;
            }
            counts.push(acc);
        }

        let mut lut = [0u16; LUT_LEN];
        for (k, slot) in lut.iter_mut().enumerate() {
            let v = LUT_MIN + k as i64;
            let idx = vals.partition_point(|&x| x < v);
            *slot = idx as u16;
        }

        Self { vals, counts, lut }
    }

    fn build_lhs_suffix(sorted_lhs: &[SmallExpr]) -> Self {
        let mut vals = Vec::new();
        let mut run_counts = Vec::new();

        let mut i = 0;
        while i < sorted_lhs.len() {
            let v = sorted_lhs[i].val;
            vals.push(v);
            let mut rc = CompactCounts::ZERO;
            while i < sorted_lhs.len() && sorted_lhs[i].val == v {
                rc.total += 1;
                let mut m = sorted_lhs[i].mask;
                while m != 0 {
                    let bit = m.trailing_zeros() as usize;
                    rc.char_counts[bit] += 1;
                    m &= m - 1;
                }
                i += 1;
            }
            run_counts.push(rc);
        }

        let n = vals.len();
        let mut counts = vec![CompactCounts::ZERO; n + 1];
        for idx in (0..n).rev() {
            counts[idx].total = counts[idx + 1].total + run_counts[idx].total;
            for c in 0..CHARSET_LEN {
                counts[idx].char_counts[c] =
                    counts[idx + 1].char_counts[c] + run_counts[idx].char_counts[c];
            }
        }

        let mut lut = [0u16; LUT_LEN];
        for (k, slot) in lut.iter_mut().enumerate() {
            let v = LUT_MIN + k as i64;
            let idx = vals.partition_point(|&x| x <= v);
            *slot = idx as u16;
        }

        Self { vals, counts, lut }
    }

    #[inline]
    fn bucket_lt(&self, v: i64) -> usize {
        if (LUT_MIN..=LUT_MAX).contains(&v) {
            self.lut[(v - LUT_MIN) as usize] as usize
        } else {
            self.vals.partition_point(|&x| x < v)
        }
    }

    #[inline]
    fn bucket_gt(&self, v: i64) -> usize {
        if (LUT_MIN..=LUT_MAX).contains(&v) {
            self.lut[(v - LUT_MIN) as usize] as usize
        } else {
            self.vals.partition_point(|&x| x <= v)
        }
    }
}

struct HistAccum<'a> {
    table: &'a ValueCountTable,
    hist: Vec<u64>,
}

impl<'a> HistAccum<'a> {
    fn new(table: &'a ValueCountTable) -> Self {
        Self {
            table,
            hist: vec![0u64; table.counts.len()],
        }
    }

    #[inline]
    fn record(&mut self, bucket: usize, expr_mask: u32, sink: &mut CountSink) {
        let entry = &self.table.counts[bucket];
        let n = entry.total;
        if n == 0 {
            return;
        }
        self.hist[bucket] += 1;
        let mut m = expr_mask | BIT_GT;
        while m != 0 {
            let i = m.trailing_zeros() as usize;
            sink.char_counts[i] += (n - entry.char_counts[i]) as u64;
            m &= m - 1;
        }
    }

    fn flush(self, sink: &mut CountSink) {
        for (bucket, &hits) in self.hist.iter().enumerate() {
            if hits == 0 {
                continue;
            }
            let entry = &self.table.counts[bucket];
            sink.total += hits * (entry.total as u64);
            for i in 0..CHARSET_LEN {
                sink.char_counts[i] += hits * (entry.char_counts[i] as u64);
            }
        }
    }
}

struct SmallLenTable {
    len: usize,
    syn_rhs_count: u64,
    lhs: Vec<SmallExpr>,
    rhs: Vec<SmallExpr>,
    rhs_prefix: ValueCountTable,
    lhs_suffix: ValueCountTable,
}

impl SmallLenTable {
    fn build(len: usize) -> Self {
        let mut rhs = Vec::new();
        let mut lhs = Vec::new();
        enum_exprs_all(len, |slice, val, mask| {
            let mut bytes = [0u8; 8];
            bytes[..len].copy_from_slice(slice);
            let e = SmallExpr {
                val,
                mask,
                len: len as u8,
                bytes,
            };
            if slice[0] != b'0' {
                lhs.push(e.clone());
            }
            rhs.push(e);
        });

        lhs.sort_unstable_by(|a, b| {
            a.val
                .cmp(&b.val)
                .then_with(|| a.bytes[..len].cmp(&b.bytes[..len]))
        });
        rhs.sort_unstable_by(|a, b| {
            a.val
                .cmp(&b.val)
                .then_with(|| a.bytes[..len].cmp(&b.bytes[..len]))
        });

        let rhs_prefix = ValueCountTable::build_rhs_prefix(&rhs);
        let lhs_suffix = ValueCountTable::build_lhs_suffix(&lhs);
        let syn_rhs_count = syntactic_rhs_count(len);

        Self {
            len,
            syn_rhs_count,
            lhs,
            rhs,
            rhs_prefix,
            lhs_suffix,
        }
    }
}

// ===========================================================================
// Pass-2 Mask-Grouped Small Tables
// ===========================================================================

struct MaskGroup {
    mask: u32,
    weight: f64,
    extreme_val: i64,
    entries: Vec<SmallExpr>,
}

struct MaskGroupTable {
    groups: Vec<MaskGroup>,
    max_weight: f64,
}

impl MaskGroupTable {
    fn build(exprs: &[SmallExpr], model: &ScoreModel, is_lhs: bool) -> Self {
        let mut map: HashMap<u32, Vec<SmallExpr>> = HashMap::new();
        for e in exprs {
            map.entry(e.mask).or_default().push(e.clone());
        }

        let mut groups: Vec<MaskGroup> = map
            .into_iter()
            .map(|(mask, mut entries)| {
                let (weight, _) = model.eval_mask(mask);
                if is_lhs {
                    entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.val));
                } else {
                    entries.sort_unstable_by_key(|e| e.val);
                }
                let extreme_val = entries[0].val;
                MaskGroup {
                    mask,
                    weight,
                    extreme_val,
                    entries,
                }
            })
            .collect();

        groups.sort_unstable_by(|a, b| b.weight.total_cmp(&a.weight));
        let max_weight = groups.first().map_or(0.0, |g| g.weight);

        Self { groups, max_weight }
    }
}

// ===========================================================================
// Streaming Pre-Packed Small Tables
// ===========================================================================

struct PackedRhsStream {
    vals: Vec<i64>,
    packed: Vec<u64>,
    lut: [u32; LUT_LEN],
}

impl PackedRhsStream {
    fn build(sorted_rhs: &[SmallExpr], s: usize) -> Self {
        debug_assert!(s <= 5);
        let mut vals = Vec::with_capacity(sorted_rhs.len());
        let mut packed = Vec::with_capacity(sorted_rhs.len());
        for e in sorted_rhs {
            vals.push(e.val);
            let mut tmp = [0u8; 8];
            tmp[..s].copy_from_slice(&e.bytes[..s]);
            tmp[s] = b'"';
            tmp[s + 1] = b'}';
            tmp[s + 2] = b'\n';
            packed.push(u64::from_ne_bytes(tmp));
        }
        let mut lut = [0u32; LUT_LEN];
        for (k, slot) in lut.iter_mut().enumerate() {
            let v = LUT_MIN + k as i64;
            *slot = vals.partition_point(|&x| x < v) as u32;
        }
        Self { vals, packed, lut }
    }

    #[inline]
    fn count_lt(&self, v: i64) -> usize {
        if (LUT_MIN..=LUT_MAX).contains(&v) {
            self.lut[(v - LUT_MIN) as usize] as usize
        } else {
            self.vals.partition_point(|&x| x < v)
        }
    }
}

struct PackedLhsStream {
    vals: Vec<i64>,
    p0: Vec<u128>,
    p1: Vec<u32>,
    lut: [u32; LUT_LEN],
}

impl PackedLhsStream {
    fn build(sorted_lhs: &[SmallExpr], s: usize) -> Self {
        debug_assert!(s <= 5);
        let mut vals = Vec::with_capacity(sorted_lhs.len());
        let mut p0 = Vec::with_capacity(sorted_lhs.len());
        let mut p1 = Vec::with_capacity(sorted_lhs.len());
        for e in sorted_lhs {
            vals.push(e.val);
            let mut tmp = [0u8; 20];
            tmp[..13].copy_from_slice(b"{\"solution\":\"");
            tmp[13..13 + s].copy_from_slice(&e.bytes[..s]);
            tmp[13 + s] = b'>';
            p0.push(u128::from_ne_bytes(tmp[0..16].try_into().unwrap()));
            p1.push(u32::from_ne_bytes(tmp[16..20].try_into().unwrap()));
        }
        let mut lut = [0u32; LUT_LEN];
        for (k, slot) in lut.iter_mut().enumerate() {
            let v = LUT_MIN + k as i64;
            *slot = vals.partition_point(|&x| x <= v) as u32;
        }
        Self { vals, p0, p1, lut }
    }

    #[inline]
    fn start_gt(&self, v: i64) -> usize {
        if (LUT_MIN..=LUT_MAX).contains(&v) {
            self.lut[(v - LUT_MIN) as usize] as usize
        } else {
            self.vals.partition_point(|&x| x <= v)
        }
    }
}

// ===========================================================================
// MITM Top-N Solver
// ===========================================================================

fn choose_cut_depth(m: usize, num_threads: usize) -> usize {
    if m <= 3 {
        1
    } else if m == 4 || num_threads <= 4 {
        2
    } else if m >= 6 {
        3
    } else {
        2
    }
}

#[inline]
fn add_mask_to_count_sink(sink: &mut CountSink, mut mask: u32) {
    sink.total += 1;
    while mask != 0 {
        let i = mask.trailing_zeros() as usize;
        sink.char_counts[i] += 1;
        mask &= mask - 1;
    }
}

pub(crate) fn solve_top_n_mitm(
    length: usize,
    n: usize,
    num_threads: usize,
    progress: &Progress,
) -> (Vec<(f64, String)>, CountSink, u64) {
    debug_assert!(length >= 3);
    let half = ((length - 1) / 2).min(MAX_MITM_HALF);
    let max_m = length - 2;

    // For tiny lengths (`L <= 6`), running sequentially avoids Rayon pool
    // spin-up latency (~5-7 ms) and finishes in ~1 ms with minimal RSS.
    let use_parallel = length >= 7 && num_threads > 1;

    let tables: Vec<SmallLenTable> = (1..=half).map(SmallLenTable::build).collect();

    let mut long_branches: Vec<ExprBranch> = Vec::new();
    for m in (half + 1)..=max_m {
        let cut = if use_parallel {
            choose_cut_depth(m, num_threads).min(m.saturating_sub(1).max(1))
        } else {
            1
        };
        long_branches.extend(collect_expr_branches(m, cut));
    }

    let pass_units = (long_branches.len() as u64).max(1);
    progress.add_total(pass_units * 2);
    progress.set_phase(PHASE_SEARCHING);

    // ---- Pass 1: exact `CountSink` and `searched_count` ----
    let mut base_counts = CountSink::new();
    let mut base_searched: u64 = 0;

    let mut eq_buf = [0u8; 20];
    for s in 1..=half {
        let rhs_slots = length - 1 - s;
        for e in &tables[s - 1].lhs {
            if let Some(rhs_mask) = format_eq_rhs_exact(e.val, rhs_slots, &mut eq_buf) {
                base_searched += 1;
                add_mask_to_count_sink(&mut base_counts, e.mask | BIT_EQ | rhs_mask);
            }
        }
    }

    if 2 * half == length - 1 {
        let tbl = &tables[half - 1];
        base_searched += (tbl.lhs.len() as u64) * tbl.syn_rhs_count;
        let mut hist = HistAccum::new(&tbl.rhs_prefix);
        for e in &tbl.lhs {
            let b = tbl.rhs_prefix.bucket_lt(e.val);
            hist.record(b, e.mask, &mut base_counts);
        }
        hist.flush(&mut base_counts);
    }

    let (par_counts, par_searched) = if long_branches.is_empty() {
        progress.inc_done();
        (CountSink::new(), 0u64)
    } else {
        let mut long_syn_searched: u64 = 0;
        for m in (half + 1)..=max_m {
            let s = length - 1 - m;
            long_syn_searched += (tables[s - 1].lhs.len() as u64) * syntactic_rhs_count(m);
        }

        let run_branch_pass1 = |sink: &mut CountSink,
                                searched: &mut u64,
                                rhs_hists: &mut [HistAccum<'_>],
                                lhs_hists: &mut [HistAccum<'_>],
                                branch: &ExprBranch| {
            if progress.is_cancelled() {
                return;
            }
            let m = branch.target_len;
            let s = length - 1 - m;
            let starts_with_zero = branch.prefix[0] == b'0';

            if s == 1 {
                let mut c = Pass1S1Consumer::new(sink, starts_with_zero);
                enum_exprs_from_branch::<false, _>(branch, None, &mut c);
                let (valid_lhs_m, eq_srch) = c.flush();
                *searched += valid_lhs_m * tables[0].syn_rhs_count + eq_srch;
            } else {
                let small = &tables[s - 1];
                let syn_s = small.syn_rhs_count;
                let rhs_h = &mut rhs_hists[s - 1];
                let lhs_h = &mut lhs_hists[s - 1];
                let mut eq_buf = [0u8; 20];
                let mut valid_lhs_m: u64 = 0;

                let mut c = NoPruneConsumer::<false, _>(|_slice: &[u8], val, mask| {
                    let b_gt = small.lhs_suffix.bucket_gt(val);
                    lhs_h.record(b_gt, mask, sink);

                    if !starts_with_zero {
                        valid_lhs_m += 1;
                        let b_lt = small.rhs_prefix.bucket_lt(val);
                        rhs_h.record(b_lt, mask, sink);

                        if let Some(rhs_mask) = format_eq_rhs_exact(val, s, &mut eq_buf) {
                            *searched += 1;
                            add_mask_to_count_sink(sink, mask | BIT_EQ | rhs_mask);
                        }
                    }
                });
                enum_exprs_from_branch::<false, _>(branch, None, &mut c);
                *searched += valid_lhs_m * syn_s;
            }
            progress.inc_done();
        };

        let (c, lhs_m_searched) = if use_parallel {
            let next_idx = AtomicUsize::new(0);
            let num_workers = num_threads.min(long_branches.len()).max(1);
            (0..num_workers)
                .into_par_iter()
                .map(|_| {
                    let mut sink = CountSink::new();
                    let mut searched = 0u64;
                    let mut rhs_hists: Vec<HistAccum<'_>> = tables
                        .iter()
                        .map(|t| HistAccum::new(&t.rhs_prefix))
                        .collect();
                    let mut lhs_hists: Vec<HistAccum<'_>> = tables
                        .iter()
                        .map(|t| HistAccum::new(&t.lhs_suffix))
                        .collect();
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= long_branches.len() {
                            break;
                        }
                        run_branch_pass1(
                            &mut sink,
                            &mut searched,
                            &mut rhs_hists,
                            &mut lhs_hists,
                            &long_branches[i],
                        );
                    }
                    for h in rhs_hists {
                        h.flush(&mut sink);
                    }
                    for h in lhs_hists {
                        h.flush(&mut sink);
                    }
                    (sink, searched)
                })
                .reduce(
                    || (CountSink::new(), 0u64),
                    |mut a, b| {
                        a.0.merge(&b.0);
                        a.1 += b.1;
                        a
                    },
                )
        } else {
            let mut sink = CountSink::new();
            let mut searched = 0u64;
            let mut rhs_hists: Vec<HistAccum<'_>> = tables
                .iter()
                .map(|t| HistAccum::new(&t.rhs_prefix))
                .collect();
            let mut lhs_hists: Vec<HistAccum<'_>> = tables
                .iter()
                .map(|t| HistAccum::new(&t.lhs_suffix))
                .collect();
            for branch in &long_branches {
                run_branch_pass1(
                    &mut sink,
                    &mut searched,
                    &mut rhs_hists,
                    &mut lhs_hists,
                    branch,
                );
            }
            for h in rhs_hists {
                h.flush(&mut sink);
            }
            for h in lhs_hists {
                h.flush(&mut sink);
            }
            (sink, searched)
        };

        (c, lhs_m_searched + long_syn_searched)
    };

    base_counts.merge(&par_counts);
    let total_searched = base_searched + par_searched;

    if n == 0 || base_counts.total == 0 || progress.is_cancelled() {
        progress.set_phase(PHASE_DONE);
        return (Vec::new(), base_counts, total_searched);
    }

    // ---- Pass 2: Branch-and-Bound Meet-in-the-Middle Top-N ----
    progress.set_phase(PHASE_SCORING);
    let probs = base_counts.probabilities();
    let top5 = base_counts.top5_mask();
    let model = ScoreModel::new(&probs, top5);
    let shared_threshold = SharedThreshold::new();

    let lhs_groups: Vec<MaskGroupTable> = tables
        .iter()
        .map(|t| MaskGroupTable::build(&t.lhs, &model, true))
        .collect();
    let rhs_groups: Vec<MaskGroupTable> = tables
        .iter()
        .map(|t| MaskGroupTable::build(&t.rhs, &model, false))
        .collect();

    let mut base_top = TopNSink::new(n, probs, top5);

    if 2 * half == length - 1 {
        let lg = &lhs_groups[half - 1];
        let rg = &rhs_groups[half - 1];
        let mut thresh = base_top.min_threshold();
        for g_l in &lg.groups {
            if g_l.weight + rg.max_weight + model.gt_weight + SCORE_EPS < thresh {
                break;
            }
            for g_r in &rg.groups {
                if g_l.weight + g_r.weight + model.gt_weight + SCORE_EPS < thresh {
                    break;
                }
                if g_l.extreme_val <= g_r.extreme_val {
                    continue;
                }
                let combined_mask = g_l.mask | g_r.mask | BIT_GT;
                let exact_score = base_top.score_mask(combined_mask);
                if exact_score < thresh {
                    continue;
                }
                for l_e in &g_l.entries {
                    if l_e.val <= g_r.extreme_val {
                        break;
                    }
                    let lb = &l_e.bytes[..l_e.len as usize];
                    for r_e in &g_r.entries {
                        if r_e.val >= l_e.val {
                            break;
                        }
                        let rb = &r_e.bytes[..r_e.len as usize];
                        base_top.accept_parts_with_score(exact_score, lb, b'>', rb);
                    }
                }
                thresh = base_top.min_threshold();
            }
        }
        shared_threshold.raise(base_top.min_threshold());
    }

    for s in 1..=half {
        let rhs_slots = length - 1 - s;
        for e in &tables[s - 1].lhs {
            if let Some(rhs_mask) = format_eq_rhs_exact(e.val, rhs_slots, &mut eq_buf) {
                let score = base_top.score_mask(e.mask | BIT_EQ | rhs_mask);
                if score >= base_top.min_threshold() {
                    base_top.accept_parts_with_score(
                        score,
                        &e.bytes[..e.len as usize],
                        b'=',
                        &eq_buf[..rhs_slots],
                    );
                }
            }
        }
    }
    shared_threshold.raise(base_top.min_threshold());

    if long_branches.is_empty() {
        progress.inc_done();
    } else {
        long_branches.sort_unstable_by(|a, b| {
            let ua = {
                let (w, rm) = model.eval_mask(a.used_mask);
                let rem = length - 1 - a.len as usize;
                model.upper_bound(w + model.gt_weight, rm | model.rank_bit[idx_of(b'>')], rem)
            };
            let ub = {
                let (w, rm) = model.eval_mask(b.used_mask);
                let rem = length - 1 - b.len as usize;
                model.upper_bound(w + model.gt_weight, rm | model.rank_bit[idx_of(b'>')], rem)
            };
            ub.total_cmp(&ua)
        });

        let run_branch_pass2 = |sink: &mut TopNSink, branch: &ExprBranch| {
            if progress.is_cancelled() {
                return;
            }
            let m = branch.target_len;
            let s = length - 1 - m;
            let lg = &lhs_groups[s - 1];
            let rg = &rhs_groups[s - 1];
            let max_other_w = lg.max_weight.max(rg.max_weight);
            let starts_with_zero = branch.prefix[0] == b'0';

            let mut pruner =
                MitmScorePruner::new(&model, &shared_threshold, length, s, max_other_w);
            pruner.sync_threshold(sink.min_threshold());

            let mut eq_buf = [0u8; 20];
            let mut consumer = PrunedConsumer(
                |slice: &[u8], val, mask, pruner: &mut MitmScorePruner<'_>| {
                    let local_min = sink.min_threshold();
                    pruner.sync_threshold(local_min);
                    let thresh = pruner.threshold;
                    let (e_gt_w, _) = model.eval_mask(mask | BIT_GT);

                    for g_l in &lg.groups {
                        if e_gt_w + g_l.weight + SCORE_EPS < thresh {
                            break;
                        }
                        if g_l.extreme_val <= val {
                            continue;
                        }
                        let exact_score = sink.score_mask(mask | g_l.mask | BIT_GT);
                        if exact_score < thresh {
                            continue;
                        }
                        for l_e in &g_l.entries {
                            if l_e.val <= val {
                                break;
                            }
                            sink.accept_parts_with_score(
                                exact_score,
                                &l_e.bytes[..l_e.len as usize],
                                b'>',
                                slice,
                            );
                        }
                    }

                    if !starts_with_zero {
                        let cur_thresh = thresh.max(sink.min_threshold());
                        for g_r in &rg.groups {
                            if e_gt_w + g_r.weight + SCORE_EPS < cur_thresh {
                                break;
                            }
                            if g_r.extreme_val >= val {
                                continue;
                            }
                            let exact_score = sink.score_mask(mask | g_r.mask | BIT_GT);
                            if exact_score < cur_thresh {
                                continue;
                            }
                            for r_e in &g_r.entries {
                                if r_e.val >= val {
                                    break;
                                }
                                sink.accept_parts_with_score(
                                    exact_score,
                                    slice,
                                    b'>',
                                    &r_e.bytes[..r_e.len as usize],
                                );
                            }
                        }

                        if let Some(rhs_mask) = format_eq_rhs_exact(val, s, &mut eq_buf) {
                            let exact_score = sink.score_mask(mask | BIT_EQ | rhs_mask);
                            if exact_score >= sink.min_threshold().max(thresh) {
                                sink.accept_parts_with_score(
                                    exact_score,
                                    slice,
                                    b'=',
                                    &eq_buf[..s],
                                );
                            }
                        }
                    }

                    let new_min = sink.min_threshold();
                    if new_min > pruner.threshold {
                        pruner.sync_threshold(new_min);
                    }
                },
            );

            enum_exprs_from_branch::<true, _>(branch, Some(pruner), &mut consumer);
            progress.inc_done();
        };

        if use_parallel {
            let next_idx = AtomicUsize::new(0);
            let num_workers = num_threads.min(long_branches.len()).max(1);
            let par_top = (0..num_workers)
                .into_par_iter()
                .map(|_| {
                    let mut sink = TopNSink::new(n, probs, top5);
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= long_branches.len() {
                            break;
                        }
                        run_branch_pass2(&mut sink, &long_branches[i]);
                    }
                    sink
                })
                .reduce(
                    || TopNSink::new(n, probs, top5),
                    |mut a, b| {
                        a.merge(b);
                        a
                    },
                );
            base_top.merge(par_top);
        } else {
            for branch in &long_branches {
                run_branch_pass2(&mut base_top, branch);
            }
        }
    }

    progress.set_phase(PHASE_DONE);
    (base_top.into_sorted(), base_counts, total_searched)
}

// ===========================================================================
// Dedicated Pooled Background Writer (L2-friendly buffers, zero Mutex on W)
// ===========================================================================

/// Per-worker buffer allocation size (exact power of two so mimalloc never
/// rounds up into the next size class; `flush_limit = buf_cap - BUF_SLACK`).
#[inline]
pub(crate) fn stream_buf_capacity(length: usize) -> usize {
    match length {
        0..=7 => 64 * 1024,
        _ => 128 * 1024,
    }
}

const BUF_SLACK: usize = 64;

pub(crate) struct PooledBufSink<'a> {
    buf: Vec<u8>,
    flush_limit: usize,
    full_tx: mpsc::SyncSender<Vec<u8>>,
    free_rx: &'a std::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
    write_failed: &'a AtomicBool,
    cancelled: &'a AtomicBool,
    count: u64,
}

impl<'a> PooledBufSink<'a> {
    fn new(
        buf_cap: usize,
        full_tx: mpsc::SyncSender<Vec<u8>>,
        free_rx: &'a std::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
        write_failed: &'a AtomicBool,
        cancelled: &'a AtomicBool,
    ) -> Self {
        // Grab a pre-allocated buffer from the main-thread-owned pool so worker
        // threads never allocate large buffers (keeping mimalloc RSS minimal!).
        let buf = free_rx
            .lock()
            .ok()
            .and_then(|rx| rx.recv().ok())
            .unwrap_or_default();
        let flush_limit = if buf.capacity() >= buf_cap {
            buf_cap - BUF_SLACK
        } else {
            write_failed.store(true, Ordering::Relaxed);
            0
        };
        Self {
            buf,
            flush_limit,
            full_tx,
            free_rx,
            write_failed,
            cancelled,
            count: 0,
        }
    }

    #[inline]
    pub(crate) fn is_stopped(&self) -> bool {
        self.write_failed.load(Ordering::Relaxed) || self.cancelled.load(Ordering::Relaxed)
    }

    #[cold]
    #[inline(never)]
    fn flush_and_swap(&mut self) {
        if self.write_failed.load(Ordering::Relaxed) {
            self.buf.clear();
            self.flush_limit = 0;
            return;
        }
        if self.buf.is_empty() {
            return;
        }
        // Send our full buffer FIRST (never blocks: `full_chan` capacity >= total_bufs),
        // then wait for a recycled buffer from the writer thread (natural backpressure,
        // zero worker-thread allocations!).
        let full_buf = std::mem::take(&mut self.buf);
        if self.full_tx.send(full_buf).is_err() {
            self.write_failed.store(true, Ordering::Relaxed);
            self.flush_limit = 0;
            return;
        }
        let next = self.free_rx.lock().ok().and_then(|rx| rx.recv().ok());
        match next {
            Some(mut empty_buf) => {
                empty_buf.clear();
                self.buf = empty_buf;
            }
            None => {
                self.write_failed.store(true, Ordering::Relaxed);
                self.flush_limit = 0;
            }
        }
    }

    #[inline]
    pub(crate) fn write_single_expr(&mut self, expr: &[u8]) {
        let line_len = expr.len() + 16;
        if self.buf.len() + line_len > self.flush_limit {
            self.flush_and_swap();
            if self.write_failed.load(Ordering::Relaxed) {
                return;
            }
        }
        let cur_len = self.buf.len();
        unsafe {
            let dst = self.buf.as_mut_ptr().add(cur_len);
            std::ptr::copy_nonoverlapping(b"{\"solution\":\"".as_ptr(), dst, 13);
            std::ptr::copy_nonoverlapping(expr.as_ptr(), dst.add(13), expr.len());
            *dst.add(13 + expr.len()) = b'"';
            *dst.add(14 + expr.len()) = b'}';
            *dst.add(15 + expr.len()) = b'\n';
            self.buf.set_len(cur_len + line_len);
        }
        self.count += 1;
    }

    #[inline]
    fn write_two_parts(&mut self, lhs: &[u8], op: u8, rhs: &[u8]) {
        let line_len = lhs.len() + 1 + rhs.len() + 16;
        if self.buf.len() + line_len > self.flush_limit {
            self.flush_and_swap();
            if self.write_failed.load(Ordering::Relaxed) {
                return;
            }
        }
        let cur_len = self.buf.len();
        unsafe {
            let dst = self.buf.as_mut_ptr().add(cur_len);
            std::ptr::copy_nonoverlapping(b"{\"solution\":\"".as_ptr(), dst, 13);
            std::ptr::copy_nonoverlapping(lhs.as_ptr(), dst.add(13), lhs.len());
            *dst.add(13 + lhs.len()) = op;
            std::ptr::copy_nonoverlapping(rhs.as_ptr(), dst.add(14 + lhs.len()), rhs.len());
            let end = 14 + lhs.len() + rhs.len();
            *dst.add(end) = b'"';
            *dst.add(end + 1) = b'}';
            *dst.add(end + 2) = b'\n';
            self.buf.set_len(cur_len + line_len);
        }
        self.count += 1;
    }

    /// Blast a batch of `E > R` solutions with zero division on the 99.9%
    /// fits-in-buffer fast path.
    #[inline]
    fn emit_batch_long_lhs(&mut self, expr: &[u8], rhs_packed: &[u64], s: usize) {
        let total = rhs_packed.len();
        let m = expr.len();
        let prefix_len = 14 + m;
        let line_len = prefix_len + s + 3;

        let mut pbuf = [0u8; 32];
        pbuf[..13].copy_from_slice(b"{\"solution\":\"");
        pbuf[13..13 + m].copy_from_slice(expr);
        pbuf[13 + m] = b'>';
        let p0 = u128::from_ne_bytes(pbuf[0..16].try_into().unwrap());
        let p1 = u64::from_ne_bytes(pbuf[16..24].try_into().unwrap());

        let cur_len = self.buf.len();
        let needed = total * line_len;
        // 99.9% fast path: entire batch fits in current buffer — ZERO division!
        if cur_len + needed <= self.flush_limit && prefix_len <= 24 {
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                for &suf in rhs_packed {
                    (dst as *mut u128).write_unaligned(p0);
                    (dst.add(16) as *mut u64).write_unaligned(p1);
                    (dst.add(prefix_len) as *mut u64).write_unaligned(suf);
                    dst = dst.add(line_len);
                }
                self.buf.set_len(cur_len + needed);
            }
            self.count += total as u64;
            return;
        }

        self.emit_batch_long_lhs_slow(p0, p1, &pbuf, prefix_len, line_len, rhs_packed);
    }

    #[cold]
    #[inline(never)]
    fn emit_batch_long_lhs_slow(
        &mut self,
        p0: u128,
        p1: u64,
        pbuf: &[u8; 32],
        prefix_len: usize,
        line_len: usize,
        rhs_packed: &[u64],
    ) {
        let p2 = u64::from_ne_bytes(pbuf[24..32].try_into().unwrap());
        let total = rhs_packed.len();
        let mut offset = 0usize;
        while offset < total {
            let avail = self.flush_limit.saturating_sub(self.buf.len());
            let mut fit = avail / line_len;
            if fit == 0 {
                self.flush_and_swap();
                if self.write_failed.load(Ordering::Relaxed) {
                    return;
                }
                fit = self.flush_limit / line_len;
            }
            let chunk = fit.min(total - offset);
            let cur_len = self.buf.len();
            let slice = &rhs_packed[offset..offset + chunk];
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                if prefix_len <= 24 {
                    for &suf in slice {
                        (dst as *mut u128).write_unaligned(p0);
                        (dst.add(16) as *mut u64).write_unaligned(p1);
                        (dst.add(prefix_len) as *mut u64).write_unaligned(suf);
                        dst = dst.add(line_len);
                    }
                } else {
                    for &suf in slice {
                        (dst as *mut u128).write_unaligned(p0);
                        (dst.add(16) as *mut u64).write_unaligned(p1);
                        (dst.add(24) as *mut u64).write_unaligned(p2);
                        (dst.add(prefix_len) as *mut u64).write_unaligned(suf);
                        dst = dst.add(line_len);
                    }
                }
                self.buf.set_len(cur_len + chunk * line_len);
            }
            self.count += chunk as u64;
            offset += chunk;
        }
    }

    /// Blast a batch of `L > E` solutions with zero division on the 99.9%
    /// fits-in-buffer fast path.
    #[inline]
    fn emit_batch_long_rhs(&mut self, lhs_p0: &[u128], lhs_p1: &[u32], s: usize, expr: &[u8]) {
        let total = lhs_p0.len();
        let m = expr.len();
        let prefix_len = 14 + s;
        let suf_len = m + 3;
        let line_len = prefix_len + suf_len;

        let mut sbuf = [0u8; 32];
        sbuf[..m].copy_from_slice(expr);
        sbuf[m] = b'"';
        sbuf[m + 1] = b'}';
        sbuf[m + 2] = b'\n';
        let s0 = u128::from_ne_bytes(sbuf[0..16].try_into().unwrap());

        let cur_len = self.buf.len();
        let needed = total * line_len;
        if cur_len + needed <= self.flush_limit && suf_len <= 16 {
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                if prefix_len <= 16 {
                    for &a in lhs_p0 {
                        (dst as *mut u128).write_unaligned(a);
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        dst = dst.add(line_len);
                    }
                } else {
                    for i in 0..total {
                        (dst as *mut u128).write_unaligned(*lhs_p0.get_unchecked(i));
                        (dst.add(16) as *mut u32).write_unaligned(*lhs_p1.get_unchecked(i));
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        dst = dst.add(line_len);
                    }
                }
                self.buf.set_len(cur_len + needed);
            }
            self.count += total as u64;
            return;
        }

        self.emit_batch_long_rhs_slow(lhs_p0, lhs_p1, prefix_len, suf_len, line_len, s0, &sbuf);
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn emit_batch_long_rhs_slow(
        &mut self,
        lhs_p0: &[u128],
        lhs_p1: &[u32],
        prefix_len: usize,
        suf_len: usize,
        line_len: usize,
        s0: u128,
        sbuf: &[u8; 32],
    ) {
        let s1 = u128::from_ne_bytes(sbuf[16..32].try_into().unwrap());
        let total = lhs_p0.len();
        let mut offset = 0usize;
        while offset < total {
            let avail = self.flush_limit.saturating_sub(self.buf.len());
            let mut fit = avail / line_len;
            if fit == 0 {
                self.flush_and_swap();
                if self.write_failed.load(Ordering::Relaxed) {
                    return;
                }
                fit = self.flush_limit / line_len;
            }
            let chunk = fit.min(total - offset);
            let cur_len = self.buf.len();
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                let p0_slice = &lhs_p0[offset..offset + chunk];
                if suf_len <= 16 {
                    if prefix_len <= 16 {
                        for &a in p0_slice {
                            (dst as *mut u128).write_unaligned(a);
                            (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                            dst = dst.add(line_len);
                        }
                    } else {
                        let p1_slice = &lhs_p1[offset..offset + chunk];
                        for i in 0..chunk {
                            (dst as *mut u128).write_unaligned(*p0_slice.get_unchecked(i));
                            (dst.add(16) as *mut u32).write_unaligned(*p1_slice.get_unchecked(i));
                            (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                            dst = dst.add(line_len);
                        }
                    }
                } else if prefix_len <= 16 {
                    for &a in p0_slice {
                        (dst as *mut u128).write_unaligned(a);
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        (dst.add(prefix_len + 16) as *mut u128).write_unaligned(s1);
                        dst = dst.add(line_len);
                    }
                } else {
                    let p1_slice = &lhs_p1[offset..offset + chunk];
                    for i in 0..chunk {
                        (dst as *mut u128).write_unaligned(*p0_slice.get_unchecked(i));
                        (dst.add(16) as *mut u32).write_unaligned(*p1_slice.get_unchecked(i));
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        (dst.add(prefix_len + 16) as *mut u128).write_unaligned(s1);
                        dst = dst.add(line_len);
                    }
                }
                self.buf.set_len(cur_len + chunk * line_len);
            }
            self.count += chunk as u64;
            offset += chunk;
        }
    }

    pub(crate) fn finish(mut self) -> u64 {
        if !self.buf.is_empty() && !self.write_failed.load(Ordering::Relaxed) {
            let full_buf = std::mem::take(&mut self.buf);
            if self.full_tx.send(full_buf).is_err() {
                self.write_failed.store(true, Ordering::Relaxed);
            }
        } else if self.buf.capacity() > 0 && !self.write_failed.load(Ordering::Relaxed) {
            // Return unused empty buffer back to the writer so it re-enters `free_rx`
            // (important when the main thread runs a tiny small-splits sink before
            // spawning `num_threads` workers!).
            let empty_buf = std::mem::take(&mut self.buf);
            let _ = self.full_tx.send(empty_buf);
        }
        self.count
    }
}

impl crate::solver::SolutionSink for PooledBufSink<'_> {
    #[inline]
    fn accept(&mut self, expr: &[u8]) {
        self.write_single_expr(expr);
    }
}

pub(crate) fn with_pooled_writer<W, F>(
    mut writer: W,
    length: usize,
    num_threads: usize,
    cancelled: &AtomicBool,
    produce: F,
) -> std::io::Result<(u64, u64)>
where
    W: Write + Send,
    F: FnOnce(&PooledWriterHandle<'_>) -> (u64, u64),
{
    let buf_cap = stream_buf_capacity(length);
    let extra_bufs = if length <= 6 { 2 } else { 4 };
    // Total buffers = `num_threads` (1 per active worker) + `extra_bufs` (in flight).
    // Both channels have capacity `total_bufs + 1`, so neither `full_tx.send` nor
    // `free_tx.send` can ever block — deadlock is impossible!
    let total_bufs = num_threads + extra_bufs;
    let chan_cap = total_bufs + 1;

    let (full_tx, full_rx) = mpsc::sync_channel::<Vec<u8>>(chan_cap);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(chan_cap);

    // Pre-allocate ALL buffers on the main thread so mimalloc backs them from
    // ONE thread's segments instead of creating per-worker 4 MiB segments!
    for _ in 0..total_bufs {
        let _ = free_tx.send(Vec::with_capacity(buf_cap));
    }

    let free_rx = std::sync::Mutex::new(free_rx);
    let write_failed = AtomicBool::new(false);

    let handle = PooledWriterHandle {
        buf_cap,
        full_tx,
        free_rx: &free_rx,
        write_failed: &write_failed,
        cancelled,
    };

    let (result, writer_res) = std::thread::scope(|scope| {
        let write_failed_ref = &write_failed;
        let writer_thread = scope.spawn(move || -> std::io::Result<()> {
            while let Ok(mut buf) = full_rx.recv() {
                if !buf.is_empty() {
                    if let Err(e) = writer.write_all(&buf) {
                        write_failed_ref.store(true, Ordering::Relaxed);
                        // Dropping `free_tx` immediately unblocks any worker
                        // waiting on `free_rx.recv()`.
                        drop(free_tx);
                        return Err(e);
                    }
                    buf.clear();
                }
                let _ = free_tx.send(buf);
            }
            writer.flush()
        });

        let counts = produce(&handle);
        drop(handle);

        let wres = writer_thread
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("writer thread panicked")));
        (counts, wres)
    });

    writer_res?;
    Ok(result)
}

pub(crate) struct PooledWriterHandle<'a> {
    buf_cap: usize,
    full_tx: mpsc::SyncSender<Vec<u8>>,
    free_rx: &'a std::sync::Mutex<mpsc::Receiver<Vec<u8>>>,
    write_failed: &'a AtomicBool,
    cancelled: &'a AtomicBool,
}

impl<'a> PooledWriterHandle<'a> {
    pub(crate) fn make_sink(&self) -> PooledBufSink<'a> {
        PooledBufSink::new(
            self.buf_cap,
            self.full_tx.clone(),
            self.free_rx,
            self.write_failed,
            self.cancelled,
        )
    }

    #[inline]
    pub(crate) fn is_stopped(&self) -> bool {
        self.write_failed.load(Ordering::Relaxed) || self.cancelled.load(Ordering::Relaxed)
    }
}

// ===========================================================================
// MITM Streaming Solver
// ===========================================================================

/// Direct single-thread buffered emitter used for small puzzles (`L <= 6`) so
/// we avoid thread-spawn and Rayon pool-init overhead completely.
struct DirectBufSink<W: Write> {
    writer: W,
    buf: Vec<u8>,
    flush_limit: usize,
    count: u64,
    err: Option<std::io::Error>,
}

impl<W: Write> DirectBufSink<W> {
    fn new(writer: W) -> Self {
        let cap = 64 * 1024;
        Self {
            writer,
            buf: Vec::with_capacity(cap),
            flush_limit: cap - BUF_SLACK,
            count: 0,
            err: None,
        }
    }

    #[cold]
    fn flush_buf(&mut self) {
        if self.err.is_some() || self.buf.is_empty() {
            return;
        }
        if let Err(e) = self.writer.write_all(&self.buf) {
            self.err = Some(e);
        }
        self.buf.clear();
    }

    #[inline]
    fn write_two_parts(&mut self, lhs: &[u8], op: u8, rhs: &[u8]) {
        if self.err.is_some() {
            return;
        }
        let line_len = lhs.len() + 1 + rhs.len() + 16;
        if self.buf.len() + line_len > self.flush_limit {
            self.flush_buf();
            if self.err.is_some() {
                return;
            }
        }
        let cur_len = self.buf.len();
        unsafe {
            let dst = self.buf.as_mut_ptr().add(cur_len);
            std::ptr::copy_nonoverlapping(b"{\"solution\":\"".as_ptr(), dst, 13);
            std::ptr::copy_nonoverlapping(lhs.as_ptr(), dst.add(13), lhs.len());
            *dst.add(13 + lhs.len()) = op;
            std::ptr::copy_nonoverlapping(rhs.as_ptr(), dst.add(14 + lhs.len()), rhs.len());
            let end = 14 + lhs.len() + rhs.len();
            *dst.add(end) = b'"';
            *dst.add(end + 1) = b'}';
            *dst.add(end + 2) = b'\n';
            self.buf.set_len(cur_len + line_len);
        }
        self.count += 1;
    }

    #[inline]
    fn emit_batch_long_lhs(&mut self, expr: &[u8], rhs_packed: &[u64], s: usize) {
        if self.err.is_some() || rhs_packed.is_empty() {
            return;
        }
        let m = expr.len();
        let prefix_len = 14 + m;
        let line_len = prefix_len + s + 3;
        let mut pbuf = [0u8; 32];
        pbuf[..13].copy_from_slice(b"{\"solution\":\"");
        pbuf[13..13 + m].copy_from_slice(expr);
        pbuf[13 + m] = b'>';
        let p0 = u128::from_ne_bytes(pbuf[0..16].try_into().unwrap());
        let p1 = u64::from_ne_bytes(pbuf[16..24].try_into().unwrap());
        let total = rhs_packed.len();
        let cur_len = self.buf.len();
        let needed = total * line_len;
        if cur_len + needed <= self.flush_limit {
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                for &suf in rhs_packed {
                    (dst as *mut u128).write_unaligned(p0);
                    (dst.add(16) as *mut u64).write_unaligned(p1);
                    (dst.add(prefix_len) as *mut u64).write_unaligned(suf);
                    dst = dst.add(line_len);
                }
                self.buf.set_len(cur_len + needed);
            }
            self.count += total as u64;
            return;
        }
        let mut offset = 0;
        while offset < total {
            let cur_len = self.buf.len();
            let avail = self.flush_limit.saturating_sub(cur_len);
            let mut fit = avail / line_len;
            if fit == 0 {
                self.flush_buf();
                if self.err.is_some() {
                    return;
                }
                fit = self.flush_limit / line_len;
            }
            let chunk = fit.min(total - offset);
            let cur_len = self.buf.len();
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                for &suf in &rhs_packed[offset..offset + chunk] {
                    (dst as *mut u128).write_unaligned(p0);
                    (dst.add(16) as *mut u64).write_unaligned(p1);
                    (dst.add(prefix_len) as *mut u64).write_unaligned(suf);
                    dst = dst.add(line_len);
                }
                self.buf.set_len(cur_len + chunk * line_len);
            }
            self.count += chunk as u64;
            offset += chunk;
        }
    }

    #[inline]
    fn emit_batch_long_rhs(&mut self, lhs_p0: &[u128], lhs_p1: &[u32], s: usize, expr: &[u8]) {
        if self.err.is_some() || lhs_p0.is_empty() {
            return;
        }
        let m = expr.len();
        let prefix_len = 14 + s;
        let line_len = prefix_len + m + 3;
        let mut sbuf = [0u8; 32];
        sbuf[..m].copy_from_slice(expr);
        sbuf[m] = b'"';
        sbuf[m + 1] = b'}';
        sbuf[m + 2] = b'\n';
        let s0 = u128::from_ne_bytes(sbuf[0..16].try_into().unwrap());
        let total = lhs_p0.len();
        let cur_len = self.buf.len();
        let needed = total * line_len;
        if cur_len + needed <= self.flush_limit {
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                if prefix_len <= 16 {
                    for &a in lhs_p0 {
                        (dst as *mut u128).write_unaligned(a);
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        dst = dst.add(line_len);
                    }
                } else {
                    for i in 0..total {
                        (dst as *mut u128).write_unaligned(*lhs_p0.get_unchecked(i));
                        (dst.add(16) as *mut u32).write_unaligned(*lhs_p1.get_unchecked(i));
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        dst = dst.add(line_len);
                    }
                }
                self.buf.set_len(cur_len + needed);
            }
            self.count += total as u64;
            return;
        }
        let mut offset = 0;
        while offset < total {
            let cur_len = self.buf.len();
            let avail = self.flush_limit.saturating_sub(cur_len);
            let mut fit = avail / line_len;
            if fit == 0 {
                self.flush_buf();
                if self.err.is_some() {
                    return;
                }
                fit = self.flush_limit / line_len;
            }
            let chunk = fit.min(total - offset);
            let cur_len = self.buf.len();
            unsafe {
                let mut dst = self.buf.as_mut_ptr().add(cur_len);
                let p0_s = &lhs_p0[offset..offset + chunk];
                if prefix_len <= 16 {
                    for &a in p0_s {
                        (dst as *mut u128).write_unaligned(a);
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        dst = dst.add(line_len);
                    }
                } else {
                    let p1_s = &lhs_p1[offset..offset + chunk];
                    for i in 0..chunk {
                        (dst as *mut u128).write_unaligned(*p0_s.get_unchecked(i));
                        (dst.add(16) as *mut u32).write_unaligned(*p1_s.get_unchecked(i));
                        (dst.add(prefix_len) as *mut u128).write_unaligned(s0);
                        dst = dst.add(line_len);
                    }
                }
                self.buf.set_len(cur_len + chunk * line_len);
            }
            self.count += chunk as u64;
            offset += chunk;
        }
    }

    fn finish(mut self) -> std::io::Result<u64> {
        self.flush_buf();
        if let Some(e) = self.err {
            return Err(e);
        }
        self.writer.flush()?;
        Ok(self.count)
    }
}

pub(crate) fn solve_streaming_mitm<W: Write + Send>(
    length: usize,
    num_threads: usize,
    writer: W,
    cancelled: &AtomicBool,
) -> std::io::Result<(u64, u64)> {
    debug_assert!(length >= 3);
    let half = ((length - 1) / 2).min(MAX_MITM_HALF);
    let max_m = length - 2;

    let tables: Vec<SmallLenTable> = (1..=half).map(SmallLenTable::build).collect();
    let packed_rhs: Vec<PackedRhsStream> = tables
        .iter()
        .map(|t| PackedRhsStream::build(&t.rhs, t.len))
        .collect();
    let packed_lhs: Vec<PackedLhsStream> = tables
        .iter()
        .map(|t| PackedLhsStream::build(&t.lhs, t.len))
        .collect();

    // Small lengths (`L <= 6`) finish in ~1 ms sequentially without spawning
    // Rayon worker threads or a background writer thread.
    if length <= 6 || num_threads <= 1 {
        let mut sink = DirectBufSink::new(writer);
        let mut searched: u64 = 0;
        let mut eq_buf = [0u8; 20];

        for s in 1..=half {
            let rhs_slots = length - 1 - s;
            for e in &tables[s - 1].lhs {
                if format_eq_rhs_exact(e.val, rhs_slots, &mut eq_buf).is_some() {
                    searched += 1;
                    sink.write_two_parts(&e.bytes[..e.len as usize], b'=', &eq_buf[..rhs_slots]);
                }
            }
        }
        if 2 * half == length - 1 {
            let tbl = &tables[half - 1];
            let pr = &packed_rhs[half - 1];
            searched += (tbl.lhs.len() as u64) * tbl.syn_rhs_count;
            for e in &tbl.lhs {
                let cnt = pr.count_lt(e.val);
                if cnt > 0 {
                    sink.emit_batch_long_lhs(&e.bytes[..e.len as usize], &pr.packed[..cnt], half);
                }
            }
        }
        for m in (half + 1)..=max_m {
            if cancelled.load(Ordering::Relaxed) || sink.err.is_some() {
                break;
            }
            let s = length - 1 - m;
            let syn_s = tables[s - 1].syn_rhs_count;
            searched += (tables[s - 1].lhs.len() as u64) * syntactic_rhs_count(m);
            let pr = &packed_rhs[s - 1];
            let pl = &packed_lhs[s - 1];
            let mut valid_lhs_m: u64 = 0;
            enum_exprs_all(m, |slice, val, _| {
                let start = pl.start_gt(val);
                if start < pl.p0.len() {
                    sink.emit_batch_long_rhs(&pl.p0[start..], &pl.p1[start..], s, slice);
                }
                if slice[0] != b'0' {
                    valid_lhs_m += 1;
                    let cnt = pr.count_lt(val);
                    if cnt > 0 {
                        sink.emit_batch_long_lhs(slice, &pr.packed[..cnt], s);
                    }
                    if format_eq_rhs_exact(val, s, &mut eq_buf).is_some() {
                        searched += 1;
                        sink.write_two_parts(slice, b'=', &eq_buf[..s]);
                    }
                }
            });
            searched += valid_lhs_m * syn_s;
        }
        let written = sink.finish()?;
        return Ok((written, searched));
    }

    let mut long_branches: Vec<ExprBranch> = Vec::new();
    for m in (half + 1)..=max_m {
        let cut = choose_cut_depth(m, num_threads).min(m.saturating_sub(1).max(1));
        long_branches.extend(collect_expr_branches(m, cut));
    }

    let mut long_syn_searched: u64 = 0;
    for m in (half + 1)..=max_m {
        let s = length - 1 - m;
        long_syn_searched += (tables[s - 1].lhs.len() as u64) * syntactic_rhs_count(m);
    }

    with_pooled_writer(writer, length, num_threads, cancelled, |wh| {
        let mut base_written: u64 = 0;
        let mut base_searched: u64 = 0;

        {
            let mut sink = wh.make_sink();
            let mut eq_buf = [0u8; 20];

            for s in 1..=half {
                let rhs_slots = length - 1 - s;
                for e in &tables[s - 1].lhs {
                    if format_eq_rhs_exact(e.val, rhs_slots, &mut eq_buf).is_some() {
                        base_searched += 1;
                        sink.write_two_parts(
                            &e.bytes[..e.len as usize],
                            b'=',
                            &eq_buf[..rhs_slots],
                        );
                    }
                }
            }

            if 2 * half == length - 1 && !sink.is_stopped() {
                let tbl = &tables[half - 1];
                let pr = &packed_rhs[half - 1];
                base_searched += (tbl.lhs.len() as u64) * tbl.syn_rhs_count;
                for e in &tbl.lhs {
                    let cnt = pr.count_lt(e.val);
                    if cnt > 0 {
                        sink.emit_batch_long_lhs(
                            &e.bytes[..e.len as usize],
                            &pr.packed[..cnt],
                            half,
                        );
                    }
                }
            }

            base_written += sink.finish();
        }

        if long_branches.is_empty() || wh.is_stopped() {
            return (base_written, base_searched);
        }

        let next_idx = AtomicUsize::new(0);
        let num_workers = num_threads.min(long_branches.len()).max(1);
        let (par_written, par_lhs_searched) = (0..num_workers)
            .into_par_iter()
            .map(|_| {
                let mut sink = wh.make_sink();
                let mut searched = 0u64;
                loop {
                    if sink.is_stopped() {
                        break;
                    }
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= long_branches.len() {
                        break;
                    }
                    let branch = &long_branches[i];
                    let m = branch.target_len;
                    let s = length - 1 - m;
                    let syn_s = tables[s - 1].syn_rhs_count;
                    let starts_with_zero = branch.prefix[0] == b'0';
                    let mut valid_lhs_m: u64 = 0;

                    if s == 1 {
                        let mut consumer =
                            NoPruneConsumer::<true, _>(|slice: &[u8], val: i64, _| {
                                if val < 9 {
                                    let start = val.max(0) as usize;
                                    sink.emit_batch_long_rhs(&LHS_1_P0[start..], &[], 1, slice);
                                }
                                if !starts_with_zero {
                                    valid_lhs_m += 1;
                                    if val > 0 {
                                        let cnt = val.min(10) as usize;
                                        sink.emit_batch_long_lhs(slice, &RHS_1_PACKED[..cnt], 1);
                                    }
                                    if (0..=9).contains(&val) {
                                        searched += 1;
                                        let d_byte = [b'0' + val as u8];
                                        sink.write_two_parts(slice, b'=', &d_byte);
                                    }
                                }
                            });
                        enum_exprs_from_branch::<false, _>(branch, None, &mut consumer);
                    } else {
                        let pr = &packed_rhs[s - 1];
                        let pl = &packed_lhs[s - 1];
                        let mut eq_buf = [0u8; 20];
                        let mut consumer =
                            NoPruneConsumer::<true, _>(|slice: &[u8], val: i64, _| {
                                let start = pl.start_gt(val);
                                if start < pl.p0.len() {
                                    sink.emit_batch_long_rhs(
                                        &pl.p0[start..],
                                        &pl.p1[start..],
                                        s,
                                        slice,
                                    );
                                }
                                if !starts_with_zero {
                                    valid_lhs_m += 1;
                                    let cnt = pr.count_lt(val);
                                    if cnt > 0 {
                                        sink.emit_batch_long_lhs(slice, &pr.packed[..cnt], s);
                                    }
                                    if format_eq_rhs_exact(val, s, &mut eq_buf).is_some() {
                                        searched += 1;
                                        sink.write_two_parts(slice, b'=', &eq_buf[..s]);
                                    }
                                }
                            });
                        enum_exprs_from_branch::<false, _>(branch, None, &mut consumer);
                    }
                    searched += valid_lhs_m * syn_s;
                }
                (sink.finish(), searched)
            })
            .reduce(|| (0u64, 0u64), |(wa, sa), (wb, sb)| (wa + wb, sa + sb));

        (
            base_written + par_written,
            base_searched + par_lhs_searched + long_syn_searched,
        )
    })
}
