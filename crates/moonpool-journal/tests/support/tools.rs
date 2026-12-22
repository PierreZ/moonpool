//! What the crash loops of the `u64` and the byte key journals share.

use moonpool_sim::SimWorld;

/// A tiny deterministic generator.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self::with_stride(seed, 0x9E37_79B9_7F4A_7C15)
    }

    /// Another stream of `seed`, one for each odd `stride`.
    pub(crate) fn with_stride(seed: u64, stride: u64) -> Self {
        Self(seed.wrapping_mul(stride) | 1)
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }

    pub(crate) fn pick<T: Copy>(&mut self, options: &[T]) -> T {
        options[usize::try_from(self.below(options.len() as u64)).expect("small")]
    }
}

/// Step the world for `handle` at most `budget` times, then cut it off
/// wherever it is.
pub(crate) async fn cut_after<T>(
    sim: &mut SimWorld,
    handle: tokio::task::JoinHandle<T>,
    budget: u64,
) {
    for _ in 0..budget {
        if handle.is_finished() {
            break;
        }
        if sim.pending_event_count() > 0 {
            sim.step();
        }
        tokio::task::yield_now().await;
    }
    handle.abort();
    // A check inside the task that failed fails the test.
    if let Err(error) = handle.await
        && error.is_panic()
    {
        std::panic::resume_unwind(error.into_panic());
    }
}
