//! Multi-core parallel solver using Rayon

use crate::mitm;
use crate::solver::{CountSink, SolutionSink, Solver, TopNSink};
use rayon::prelude::*;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

/// Live progress of a parallel solve, shared between the Rayon worker threads
/// (which bump `done` as each prefix branch finishes) and an outside observer
/// such as the SSE progress endpoint.
///
/// The unit of progress is a *branch* — the fine-grained prefix partitions that
/// [`ParallelSolver::collect_branches`] produces, which is exactly "the
/// multi-threaded task completion" the progress bar is meant to show. Updating
/// it costs one relaxed atomic add per branch (there are ~16×threads branches),
/// so it does not measurably affect solve throughput.
#[derive(Debug)]
pub struct Progress {
    /// Branch-tasks completed so far.
    done: AtomicU64,
    /// Total branch-tasks to complete. 0 until the branch set is known; for the
    /// top-N two-pass solve this counts both passes (2 × branch count).
    total: AtomicU64,
    /// Coarse phase: 0 = preparing, 1 = searching (or pass 1), 2 = top-N
    /// scoring (pass 2), 3 = finished.
    phase: AtomicU8,
    /// Set when the consumer has gone away (e.g. the SSE client disconnected).
    /// Worker threads check this between branches and stop early so an abandoned
    /// solve does not keep all cores busy running to completion.
    cancelled: AtomicBool,
}

/// Phase constants for [`Progress::phase`].
pub const PHASE_PREPARING: u8 = 0;
pub const PHASE_SEARCHING: u8 = 1;
pub const PHASE_SCORING: u8 = 2;
pub const PHASE_DONE: u8 = 3;

impl Progress {
    pub fn new() -> Self {
        Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            phase: AtomicU8::new(PHASE_PREPARING),
            cancelled: AtomicBool::new(false),
        }
    }

    /// Signal worker threads to stop early (the consumer has disconnected).
    #[inline]
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) has been called.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn add_total(&self, n: u64) {
        self.total.fetch_add(n, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn set_phase(&self, p: u8) {
        self.phase.store(p, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn inc_done(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    /// `(done, total, phase)` read atomically-enough for display (relaxed loads;
    /// the values are monotonic so a torn read only ever under-reports briefly).
    pub fn snapshot(&self) -> (u64, u64, u8) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
            self.phase.load(Ordering::Relaxed),
        )
    }
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

/// Parallel solver that distributes work across multiple CPU cores
pub struct ParallelSolver {
    pub solver: Solver,
    pub num_threads: usize,
}

impl ParallelSolver {
    pub fn new(solver: Solver, num_threads: Option<usize>) -> Self {
        let num_threads = num_threads.unwrap_or_else(num_cpus::get);
        Self {
            solver,
            num_threads,
        }
    }

    /// Run `f` on a Rayon pool sized to `self.num_threads`.
    ///
    /// When the requested count already matches the ambient pool (the common
    /// case: `num_threads` defaulted to the CPU count, which is also Rayon's
    /// global-pool size), `f` runs directly on that pool — avoiding the cost of
    /// spawning and tearing down a fresh set of OS threads on every call. This
    /// matters in the server, where a solve happens per request. Only an
    /// explicit, differing thread count builds a transient pool.
    fn run_in_pool<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        if self.num_threads == rayon::current_num_threads() {
            f()
        } else {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.num_threads)
                .build()
                .expect("failed to build rayon thread pool")
                .install(f)
        }
    }

    /// Partition the search into fine-grained prefix branches.
    ///
    /// The prefix is deepened until there are comfortably more branches than
    /// threads (or we run out of expression length), so Rayon's work-stealing
    /// keeps every core busy despite highly uneven branch sizes. Solutions
    /// whose main operator lands before the chosen depth terminate during
    /// branch collection and are returned as `eager_results`.
    ///
    /// Each `collect_branches_at_depth` call re-runs the search from scratch,
    /// so the deeper call's `eager_results` is a superset of the shallower
    /// one's — keeping only the final depth's results is correct (not lossy).
    fn collect_branches(&self) -> (Vec<crate::solver::Branch>, Vec<String>, u64) {
        let target = self.num_threads.saturating_mul(16).max(16);
        let max_depth = self.solver.length.saturating_sub(1).max(1);
        let mut depth = 1;
        let (mut branches, mut eager_results, mut searched) =
            self.solver.collect_branches_at_depth(depth);
        while branches.len() < target && depth < max_depth {
            depth += 1;
            let next = self.solver.collect_branches_at_depth(depth);
            branches = next.0;
            eager_results = next.1;
            searched = next.2;
        }
        (branches, eager_results, searched)
    }

    /// Solve using multiple threads via Rayon.
    ///
    /// This only changes how the identical search is divided — solutions and
    /// the total searched count match the single-threaded solver exactly.
    pub fn solve(&self) -> (Vec<String>, u64) {
        self.solve_with_progress(&Progress::new())
    }

    /// Like [`solve`](Self::solve), but reports branch-completion progress
    /// through the shared `progress` handle (see [`Progress`]). The returned
    /// solutions and searched count are identical to `solve`.
    pub fn solve_with_progress(&self, progress: &Progress) -> (Vec<String>, u64) {
        let (branches, mut eager_results, mut searched) = self.collect_branches();
        progress.add_total(branches.len() as u64);
        progress.set_phase(PHASE_SEARCHING);

        // Solve every branch and assemble the sorted result set within a single
        // pool acquisition (both the per-branch search and the final sort run in
        // parallel).
        let mut results = self.run_in_pool(|| {
            let outcomes: Vec<(Vec<String>, u64)> = branches
                .par_iter()
                .map(|branch| {
                    // Skip remaining work if the consumer disconnected.
                    if progress.is_cancelled() {
                        return (Vec::new(), 0);
                    }
                    let out = self.solver.solve_from_prefix(branch);
                    progress.inc_done();
                    out
                })
                .collect();

            let total_len =
                eager_results.len() + outcomes.iter().map(|(r, _)| r.len()).sum::<usize>();
            let mut results: Vec<String> = Vec::with_capacity(total_len);
            results.append(&mut eager_results);
            for (branch_results, branch_searched) in outcomes {
                searched += branch_searched;
                results.extend(branch_results);
            }

            // Branches partition the search space by prefix, so they never
            // produce duplicates; sort for a deterministic order (parallelized —
            // the result set can be millions of strings).
            results.par_sort_unstable();
            results
        });

        // The dedup is a defensive no-op (branches are disjoint by prefix).
        results.dedup();
        progress.set_phase(PHASE_DONE);

        (results, searched)
    }

    /// Stream every solution to `writer` as JSON Lines (one `{"solution":"..."}`
    /// per line) without ever materializing the full solution set in memory.
    /// Returns the total number of complete expressions evaluated.
    ///
    /// Output order is unspecified (solutions are written as branches finish on
    /// arbitrary threads). Use the default `solve` or `solve_top_n` when a
    /// deterministic order is required.
    /// Returns `(solutions_written, searched_count)`.
    ///
    /// `cancelled` lets a consumer abort early: worker threads check it before
    /// each branch and stop, so a disconnected streaming client doesn't keep all
    /// cores searching to completion (Rayon's `map`/`reduce` does not itself
    /// short-circuit when a write returns `BrokenPipe`).
    pub fn solve_to_writer<W: Write + Send>(
        &self,
        writer: W,
        cancelled: &AtomicBool,
    ) -> std::io::Result<(u64, u64)> {
        let len = self.solver.length;
        if self.solver.is_unconstrained() && (3..=2 * mitm::MAX_MITM_HALF + 2).contains(&len) {
            return self.run_in_pool(|| {
                mitm::solve_streaming_mitm(len, self.num_threads, writer, cancelled)
            });
        }

        let (branches, eager_results, eager_searched) = self.collect_branches();

        self.run_in_pool(|| {
            mitm::with_pooled_writer(writer, len, self.num_threads, cancelled, |wh| {
                // Eager `=` solutions found during branch collection.
                let mut esink = wh.make_sink();
                for sol in &eager_results {
                    esink.write_single_expr(sol.as_bytes());
                }
                let eager_written = esink.finish();

                if wh.is_stopped() {
                    return (eager_written, eager_searched);
                }

                let next_idx = AtomicUsize::new(0);
                let num_workers = self.num_threads.min(branches.len()).max(1);
                let (branch_written, branch_searched) = if branches.is_empty() {
                    (0u64, 0u64)
                } else {
                    (0..num_workers)
                        .into_par_iter()
                        .map(|_| {
                            let mut sink = wh.make_sink();
                            let mut searched = 0u64;
                            loop {
                                if sink.is_stopped() {
                                    break;
                                }
                                let i = next_idx.fetch_add(1, Ordering::Relaxed);
                                if i >= branches.len() {
                                    break;
                                }
                                searched +=
                                    self.solver.solve_from_prefix_into(&branches[i], &mut sink);
                            }
                            (sink.finish(), searched)
                        })
                        .reduce(|| (0u64, 0u64), |(wa, sa), (wb, sb)| (wa + wb, sa + sb))
                };

                (
                    eager_written + branch_written,
                    eager_searched + branch_searched,
                )
            })
        })
    }

    /// Return the `n` most probable solutions, scored exactly as
    /// `server::compute_recommended` (sum of unique-character probabilities,
    /// plus 50 per global top-5 character). Memory is bounded by `O(threads * n)`
    /// — the full solution set is never stored.
    ///
    /// Two passes over the (deterministic) search: pass one accumulates the
    /// global character-frequency statistics the score depends on; pass two
    /// scores each solution and keeps the top `n`. Returns the kept solutions
    /// sorted by score descending (ties broken by expression ascending) and the
    /// total searched count.
    pub fn solve_top_n(&self, n: usize) -> (Vec<(f64, String)>, u64) {
        let (scored, _counts, searched) = self.solve_top_n_with_counts(n);
        (scored, searched)
    }

    /// Like [`solve_top_n`](Self::solve_top_n), but also returns the
    /// character-frequency statistics gathered in pass one over the *entire*
    /// solution set — not just the kept top-N. The web API uses these to report
    /// character probabilities across all solutions while returning only the
    /// ranked top-N subset (the top-N's own frequencies would be misleading).
    pub fn solve_top_n_with_counts(&self, n: usize) -> (Vec<(f64, String)>, CountSink, u64) {
        self.solve_top_n_with_counts_progress(n, &Progress::new())
    }

    /// Like [`solve_top_n_with_counts`](Self::solve_top_n_with_counts), but
    /// reports branch-completion progress through `progress`. Both passes are
    /// counted (so `total` is 2 × the branch count), and `phase` moves from
    /// [`PHASE_SEARCHING`] (pass 1) to [`PHASE_SCORING`] (pass 2).
    pub fn solve_top_n_with_counts_progress(
        &self,
        n: usize,
        progress: &Progress,
    ) -> (Vec<(f64, String)>, CountSink, u64) {
        let len = self.solver.length;
        if self.solver.is_unconstrained() && (3..=2 * mitm::MAX_MITM_HALF + 2).contains(&len) {
            return self.run_in_pool(|| mitm::solve_top_n_mitm(len, n, self.num_threads, progress));
        }

        let (branches, eager_results, eager_searched) = self.collect_branches();
        // Two passes over the same branch set.
        progress.add_total(branches.len() as u64 * 2);
        progress.set_phase(PHASE_SEARCHING);

        // Both passes share a single pool acquisition. The sequential glue
        // between them (folding eager solutions, deriving probabilities and the
        // top-5 mask) is cheap and just runs on the calling thread.
        let (base_top, base_counts, searched) = self.run_in_pool(|| {
            // ---- Pass 1: character-frequency statistics over all solutions. ----
            let mut base_counts = CountSink::new();
            for sol in &eager_results {
                base_counts.accept(sol.as_bytes());
            }

            let next_p1 = AtomicUsize::new(0);
            let workers_p1 = self.num_threads.min(branches.len()).max(1);
            let (counts, branch_searched) = if branches.is_empty() {
                (CountSink::new(), 0u64)
            } else {
                (0..workers_p1)
                    .into_par_iter()
                    .map(|_| {
                        let mut sink = CountSink::new();
                        let mut searched = 0u64;
                        loop {
                            if progress.is_cancelled() {
                                break;
                            }
                            let i = next_p1.fetch_add(1, Ordering::Relaxed);
                            if i >= branches.len() {
                                break;
                            }
                            searched += self.solver.solve_from_prefix_into(&branches[i], &mut sink);
                            progress.inc_done();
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
            };
            base_counts.merge(&counts);
            let searched = eager_searched + branch_searched;

            let probs = base_counts.probabilities();
            let top5 = base_counts.top5_mask();

            // ---- Pass 2: branch-and-bound top-N scoring. ----
            progress.set_phase(PHASE_SCORING);
            let mut base_top = TopNSink::new(n, probs, top5);
            for sol in &eager_results {
                base_top.accept(sol.as_bytes());
            }

            let model = mitm::ScoreModel::new(&probs, top5);
            let shared_threshold = mitm::SharedThreshold::new();
            shared_threshold.raise(base_top.min_threshold());

            let mut scored_branches = branches;
            scored_branches.sort_unstable_by(|a, b| {
                let ua = a.prefix_score_upper_bound(len, &model);
                let ub = b.prefix_score_upper_bound(len, &model);
                ub.total_cmp(&ua)
            });

            let next_p2 = AtomicUsize::new(0);
            let workers_p2 = self.num_threads.min(scored_branches.len()).max(1);
            let merged = if scored_branches.is_empty() {
                TopNSink::new(n, probs, top5)
            } else {
                (0..workers_p2)
                    .into_par_iter()
                    .map(|_| {
                        let mut sink = TopNSink::new(n, probs, top5);
                        loop {
                            if progress.is_cancelled() {
                                break;
                            }
                            let i = next_p2.fetch_add(1, Ordering::Relaxed);
                            if i >= scored_branches.len() {
                                break;
                            }
                            self.solver.solve_from_prefix_top_n_pruned(
                                &scored_branches[i],
                                &mut sink,
                                &model,
                                &shared_threshold,
                            );
                            progress.inc_done();
                        }
                        sink
                    })
                    .reduce(
                        || TopNSink::new(n, probs, top5),
                        |mut a, b| {
                            a.merge(b);
                            a
                        },
                    )
            };
            base_top.merge(merged);

            (base_top, base_counts, searched)
        });

        progress.set_phase(PHASE_DONE);
        (base_top.into_sorted(), base_counts, searched)
    }
}
