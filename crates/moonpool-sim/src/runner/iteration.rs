//! Iteration control and deterministic seed generation.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::builder::IterationControl;
use super::wall_clock;

/// The `SplitMix64` increment (the golden ratio in 64 bits).
const SPLITMIX64_GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;

/// The seed of iteration `index` (0-based) of a run with `base_seed`: output
/// `index` of a `SplitMix64` generator seeded with `base_seed`. A fixed
/// function, so a pinned base seed gives the same seeds on every toolchain.
fn iteration_seed(base_seed: u64, index: usize) -> u64 {
    let step = (index as u64).wrapping_add(1);
    crate::sim::rng::mix64(base_seed.wrapping_add(step.wrapping_mul(SPLITMIX64_GAMMA)))
}

/// One iteration of a campaign: its place in the seed sequence and its seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Iteration {
    /// The place in the sequence, from 1.
    pub(crate) number: usize,
    pub(crate) seed: u64,
}

/// The seed sequence of a campaign, shared by the threads that run it: each
/// iteration is given out once, in order.
pub(crate) struct SeedSequence {
    limit: usize,
    /// The seeds that open the sequence (debug seeds, a corpus).
    seeds: Vec<u64>,
    base_seed: u64,
    /// The number of iterations given out.
    given: AtomicUsize,
    stopped: AtomicBool,
}

impl SeedSequence {
    /// The sequence of `seeds`, then of the seeds drawn from `base_seed`, up
    /// to the limit of `control`. `None` draws the base seed from the wall
    /// clock.
    pub(crate) fn new(control: &IterationControl, seeds: Vec<u64>, base_seed: Option<u64>) -> Self {
        let (IterationControl::FixedCount(limit)
        | IterationControl::UntilCoverageStable {
            max_iterations: limit,
            ..
        }) = control;
        Self {
            limit: *limit,
            seeds,
            base_seed: base_seed.unwrap_or_else(wall_clock::default_base_seed),
            given: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
        }
    }

    /// The next iteration, or `None` at the limit or after [`Self::stop`].
    pub(crate) fn next(&self) -> Option<Iteration> {
        if self.stopped.load(Ordering::Relaxed) {
            return None;
        }
        // Only the count is shared, so no other memory needs an order.
        let index = self
            .given
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |given| {
                (given < self.limit).then_some(given + 1)
            })
            .ok()?;
        let seed = self
            .seeds
            .get(index)
            .copied()
            .unwrap_or_else(|| iteration_seed(self.base_seed, index));
        let number = index + 1;
        tracing::info!(
            iteration = number,
            seed,
            limit = self.limit,
            "starting simulation iteration"
        );
        Some(Iteration { number, seed })
    }

    /// Give out no further iteration.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// Identity of this whole `run()` invocation.
    ///
    /// The base seed every generated iteration seed is derived from — fresh
    /// per invocation (wall-clock entropy) even when the caller pins explicit
    /// debug seeds, which is exactly what distinguishes one execution from
    /// another. Metric query results carry it alongside the per-iteration
    /// seed: the seed says *what* to replay, the run id says *which run* the
    /// number came from.
    pub(crate) fn run_id(&self) -> u64 {
        self.base_seed
    }

    /// The most iterations the campaign runs: the fixed count, or the cap
    /// under coverage-stable control.
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The seed sequence is `SplitMix64` of the base seed: pinned values, so a
    /// toolchain update cannot change them (#460).
    #[test]
    fn iteration_seeds_are_splitmix64_of_the_base_seed() {
        // Reference outputs of `SplitMix64` seeded with 0.
        assert_eq!(iteration_seed(0, 0), 0xe220_a839_7b1d_cdaf);
        assert_eq!(iteration_seed(0, 1), 0x6e78_9e6a_a1b9_65f4);
        assert_eq!(iteration_seed(0, 2), 0x06c4_5d18_8009_454f);

        let sequence = SeedSequence::new(&IterationControl::FixedCount(3), Vec::new(), Some(0));
        let seeds: Vec<u64> = std::iter::from_fn(|| sequence.next())
            .map(|iteration| iteration.seed)
            .collect();
        assert_eq!(
            seeds,
            vec![
                0xe220_a839_7b1d_cdaf,
                0x6e78_9e6a_a1b9_65f4,
                0x06c4_5d18_8009_454f
            ]
        );
    }
}
