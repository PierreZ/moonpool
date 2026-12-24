//! Fault-injection points for shipped code: `buggify!`, `hint!` and
//! `cpu_charge`, with zero dependencies.
//!
//! Shipped code marks the places where a simulator may make life hard. In
//! production every mark is inert. In a `moonpool-sim` run the simulator
//! decides, from the seed, what happens there. The code never runs a
//! `Sim*` variant of itself. This crate holds only the marks and their
//! disabled-by-default state, so a production crate or a sans-I/O library
//! can depend on it without pulling in a simulation runtime. It compiles on
//! `wasm32-unknown-unknown`, macOS and Linux.
//!
//! ## Five kinds of marks
//!
//! | Mark | The code says | The simulator may |
//! |------|---------------|-------------------|
//! | [`buggify!`] and friends | "a rare but legal branch is here" | force the branch |
//! | [`hint!`] | "a crash right here would be interesting" | reboot the calling process |
//! | [`cpu_charge`] | "I just did this much CPU work" | move the process clock forward |
//! | [`shard!`] | "these machines hold this data, and it must keep this much" | keep every reboot, wipe and storage fault inside the rule |
//! | [`record!`] | "the bytes I write next are this record of that shard" | damage one record on one machine, and keep the rule for each record |
//!
//! ## Buggify: two-phase activation
//!
//! Buggify comes from `FoundationDB`. Each location is **activated** once per
//! simulation run, on its first encounter. `moonpool-sim` activates a location
//! with probability 0.5. An active location then **fires** on some of its
//! calls: 25% for [`buggify!`], a site rate for [`buggify_with_prob!`]. A bug
//! that needs a rare branch becomes likely instead of lucky, and a location
//! that stays inactive for a whole run lets the other paths run clean.
//!
//! ```rust
//! use moonpool_buggify::{buggify, buggify_range, buggify_with_prob};
//!
//! fn flush(buffer: &mut Vec<u8>) -> usize {
//!     if buggify!() {
//!         // An active location fires on 25% of calls: take the slow path.
//!     }
//!     if buggify_with_prob!(0.01) {
//!         // A site rate of its own.
//!     }
//!     // Stretch a value: `Some` only when the location is active and fires.
//!     let batch = buggify_range!(0.1, 1..4).unwrap_or(64);
//!     buffer.clear();
//!     usize::try_from(batch).unwrap_or(64)
//! }
//!
//! // Outside a simulation every site is inert.
//! let mut buffer = vec![1, 2, 3];
//! assert_eq!(flush(&mut buffer), 64);
//! ```
//!
//! | Macro | Result | Silent in the recovery tail |
//! |-------|--------|-----------------------------|
//! | [`buggify!`] | `bool`, 25% per call while active | no |
//! | [`buggify_with_prob!`] | `bool`, at a site rate | no |
//! | [`buggify_fault_with_prob!`] | `bool`, for a site that makes an operation fail | yes |
//! | [`buggify_named!`] | `bool`, keyed by a label a harness can force with [`set_activation`] | yes |
//! | [`buggify_pick!`] | `Option<usize>`: an index in `0..n` | no |
//! | [`buggify_range!`] | `Option<u64>`: a value in a range | no |
//!
//! `buggify_knob!`, which moves a tunable to an extreme value on some seeds,
//! needs the simulation's random helpers and lives in `moonpool-sim`.
//!
//! ### Per-seed scenarios
//!
//! [`buggify_named!`] keys a location by a stable label instead of its
//! `file:line`. A harness then calls [`set_activation`] at the start of a
//! run to switch that location on or off together with the other parts of a
//! scenario. The scenario does not depend on the product of independent
//! activation coins. This is swarm testing at the level of code paths.
//!
//! ### The recovery tail
//!
//! When the simulation's chaos window closes, the runtime calls
//! [`buggify_enter_recovery`]. From then on the disruptive sites
//! ([`buggify_fault_with_prob!`], [`buggify_named!`] and [`hint!`]) stay
//! silent, so the system gets a quiet tail to recover in and liveness
//! checks are fair.
//!
//! ## Hints
//!
//! [`hint!`] names a moment, never a fault:
//!
//! ```rust
//! # async fn commit() {
//! // ... the batch is synced ...
//! moonpool_buggify::hint!("batch durable, not sent").await;
//! // ... now send it to the peers ...
//! # }
//! ```
//!
//! In a simulation the point is a disruptive buggify location of its own.
//! When it fires, the simulator's sink may reboot the calling process there,
//! under the seed's attrition regime, when the fault engine admits the
//! reboot. A killed caller's future never resolves. Outside a
//! simulation the future resolves at once. See the [`hint`](mod@hint) module.
//!
//! ## CPU charges
//!
//! [`cpu_charge`] tells a simulator with a CPU model that the caller just
//! did a known amount of work. The calling process's clock moves forward by
//! that cost times its slowness, so gray-failure (slow machine) scenarios
//! reach the code. Outside such a simulation the call does nothing. See the
//! [`cpu`] module.
//!
//! ## How a simulation runtime drives this crate
//!
//! 1. It installs its seeded random source with [`set_random_source`].
//! 2. It enables buggify for a run with [`buggify_init`], which also clears
//!    every activation decision.
//! 3. It installs the [`hint::Sink`] and, with a CPU model, the [`cpu::Sink`].
//!    [`buggify_init`] and [`buggify_reset`] also clear the [`run`] state.
//! 4. It calls [`buggify_enter_recovery`] when the chaos window closes.
//! 5. It disables buggify again with [`buggify_reset`].
//!
//! Every draw comes from the installed source, in a stable order, so a seed
//! replays the same activations and firings. [`is_simulated`] says whether a
//! simulation is running. Code may use it to tilt rates or add checks, but
//! never to change an outcome a caller can observe.
//!
//! State is thread-local, which matches the single-threaded deterministic
//! executor of a simulation. Every path into this crate shares it: a macro
//! called through `moonpool_sim::buggify!` hits the same state as
//! `moonpool_buggify::buggify!`.

#![deny(missing_docs)]

pub mod cpu;
pub mod hint;
pub mod record;
pub mod run;
pub mod shard;

pub use cpu::cpu_charge;

use std::cell::RefCell;
use std::collections::BTreeMap;

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Deterministic random source: returns an `f64` in `[0.0, 1.0)`.
///
/// A plain function pointer so the crate stays dependency-free; simulation
/// runtimes install their seeded generator (e.g. `sim_random_f64`).
pub type RandomSource = fn() -> f64;

#[derive(Default)]
struct State {
    enabled: bool,
    /// The run entered its recovery tail: fault sites stay silent.
    recovering: bool,
    active_locations: BTreeMap<&'static str, bool>,
    activation_prob: f64,
    random_source: Option<RandomSource>,
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

/// Whether this thread runs a simulation: buggify is enabled and has a
/// random source (`FoundationDB`'s `g_network->isSimulated()`).
///
/// Code under test may use it to tilt rates, cadences and extra checks in
/// simulation. It should never change an outcome a caller can observe.
#[must_use]
pub fn is_simulated() -> bool {
    with_state(|state| state.enabled && state.random_source.is_some())
}

/// Install the deterministic random source for activation and firing draws.
///
/// Called by the simulation runtime before [`buggify_init`]. Without an
/// installed source, buggify stays inert even if enabled.
pub fn set_random_source(source: RandomSource) {
    with_state(|state| state.random_source = Some(source));
}

/// Remove the installed random source, returning buggify to its inert state.
pub fn clear_random_source() {
    with_state(|state| state.random_source = None);
}

/// Initialize buggify for a simulation run.
///
/// Clears per-location activation decisions from any previous run and enables
/// firing with the given activation probability. The firing probability is
/// not a run-level knob: [`buggify!`] fires an active location at 25% per
/// call, and [`buggify_with_prob!`] takes its own per-site rate. The random
/// source must have been installed via [`set_random_source`] for call sites
/// to fire.
pub fn buggify_init(activation_prob: f64) {
    with_state(|state| {
        state.enabled = true;
        state.recovering = false;
        state.active_locations.clear();
        state.activation_prob = activation_prob;
    });
    run::clear();
}

/// Reset/disable buggify.
///
/// After this call every buggify site evaluates to `false` until the next
/// [`buggify_init`]. The installed random source is left in place; use
/// [`clear_random_source`] to remove it as well.
pub fn buggify_reset() {
    with_state(|state| {
        state.enabled = false;
        state.recovering = false;
        state.active_locations.clear();
        state.activation_prob = 0.0;
    });
    run::clear();
}

/// Enter the run's recovery tail: from now until the next
/// [`buggify_init`], every [`buggify_fault_with_prob!`] site evaluates to
/// `false` without drawing, while [`buggify!`] and [`buggify_with_prob!`]
/// sites keep firing.
///
/// A simulation runtime calls this when its chaos window closes, so the
/// system under test gets a quiet tail to recover in (`FoundationDB` gates
/// its disruptive sites on `speedUpSimulation` for the same reason).
pub fn buggify_enter_recovery() {
    with_state(|state| state.recovering = true);
}

/// Leave a recovery tail that was only a quiet gap: the disruptive sites
/// fire again, as before [`buggify_enter_recovery`]. A simulation runtime
/// calls this when a later chaos window of the same run starts. The sites'
/// activation decisions stay those of the run.
pub fn buggify_exit_recovery() {
    with_state(|state| state.recovering = false);
}

/// Whether [`buggify_enter_recovery`] ran since the last [`buggify_init`]
/// (or the last [`buggify_exit_recovery`]).
#[must_use]
pub fn buggify_is_recovering() -> bool {
    with_state(|state| state.recovering)
}

/// Internal implementation backing [`buggify_fault_with_prob!`]: silent,
/// with no draw, once the run is recovering; otherwise
/// [`buggify_internal`].
#[must_use]
pub fn buggify_fault_internal(prob: f64, location: &'static str) -> bool {
    if buggify_is_recovering() {
        return false;
    }
    buggify_internal(prob, location)
}

/// Decide the named location `label` ([`buggify_named!`]) for the current
/// run: `active` replaces its own activation draw.
///
/// A harness calls it when a per-seed scenario needs that location on (or
/// off) together with its other ingredients, so the scenario does not hang
/// on the product of independent activation coins. Call it before the
/// location's first encounter, or at any time to override the decision; it
/// draws nothing. [`buggify_init`] clears it with every other decision.
pub fn set_activation(label: &'static str, active: bool) {
    with_state(|state| {
        state.active_locations.insert(label, active);
    });
}

/// Internal implementation backing [`buggify_named!`]: a disruptive site
/// ([`buggify_fault_internal`]) whose location is its `label`, so a harness
/// can name it in [`set_activation`].
#[must_use]
pub fn buggify_named_internal(prob: f64, label: &'static str) -> bool {
    buggify_fault_internal(prob, label)
}

/// Internal buggify implementation backing the [`buggify!`] and
/// [`buggify_with_prob!`] macros.
///
/// Decides activation for `location` on first encounter (one random draw),
/// then fires probabilistically on each call while active (one draw per call).
/// Draw order and count are stable for a given call sequence, so seeded replay
/// through an installed [`RandomSource`] is exact.
#[must_use]
pub fn buggify_internal(prob: f64, location: &'static str) -> bool {
    with_state(|state| {
        if !state.enabled || prob <= 0.0 {
            return false;
        }
        let Some(random) = state.random_source else {
            return false;
        };
        let activation_prob = state.activation_prob;

        // Decide activation on first encounter
        let is_active = *state
            .active_locations
            .entry(location)
            .or_insert_with(|| random() < activation_prob);

        // If active, fire probabilistically
        is_active && random() < prob
    })
}

/// A rare-branch site that fires on 25% of calls while its location is
/// active.
///
/// The location is the call site's `file:line`. It is activated once per run
/// on its first encounter. Outside a simulation it evaluates to `false` and
/// draws nothing.
///
/// ```rust
/// use moonpool_buggify::buggify;
///
/// let timeout_ms = if buggify!() { 1 } else { 500 };
/// assert_eq!(timeout_ms, 500); // inert outside a simulation
/// ```
#[macro_export]
macro_rules! buggify {
    () => {
        $crate::buggify_internal(0.25, concat!(file!(), ":", line!()))
    };
}

/// A rare-branch site that fires at the site rate `$prob` per call while its
/// location is active.
///
/// Same two-phase model as [`buggify!`]: activation is decided once per run,
/// firing on every call. Use a low rate on a hot path. Outside a simulation it
/// evaluates to `false`.
///
/// ```rust
/// use moonpool_buggify::buggify_with_prob;
///
/// fn should_drop_cache() -> bool {
///     buggify_with_prob!(0.01)
/// }
/// assert!(!should_drop_cache());
/// ```
#[macro_export]
macro_rules! buggify_with_prob {
    ($prob:expr) => {
        $crate::buggify_internal($prob as f64, concat!(file!(), ":", line!()))
    };
}

/// Buggify a **disruptive** site with a custom probability: one that makes
/// an operation fail (a cut session, a refused request) rather than merely
/// take a rare path.
///
/// Same two-phase model as [`buggify_with_prob!`] during the chaos window;
/// silent once the simulation entered its recovery tail
/// ([`buggify_enter_recovery`]), so liveness checks made after the chaos
/// window are not failed by injection that should have stopped with it.
#[macro_export]
macro_rules! buggify_fault_with_prob {
    ($prob:expr) => {
        $crate::buggify_fault_internal($prob as f64, concat!(file!(), ":", line!()))
    };
}

/// A **disruptive** site keyed by a stable `label` (a `&'static str`)
/// instead of its `file:line`, so a harness can decide its activation per
/// seed with [`set_activation`]. Otherwise it is [`buggify_fault_with_prob!`]:
/// activated once per run on first encounter, fired at `prob` per call
/// while active, silent in the recovery tail.
///
/// Use it for a per-seed decision a scenario couples with others: with
/// `prob` 1.0 the location's activation is the per-seed draw. Every label
/// must be unique in the program: two sites with one label share one
/// activation.
#[macro_export]
macro_rules! buggify_named {
    ($label:expr, $prob:expr) => {
        $crate::buggify_named_internal($prob as f64, $label)
    };
}

/// Name an interesting moment; the simulator decides whether to strike there.
/// Await the result.
///
/// `hint!("label")` fires at [`hint::POINT_PROB`] (5%) per call while its
/// location is active, and `hint!("label", 0.2)` at a site rate. The label is
/// a string literal. It keys the point's activation, so a harness can force
/// it per seed with [`set_activation`], and it reaches the simulator's sink
/// and any harness veto: keep it stable and unique. See [`hint::at`] for the
/// full contract.
///
/// ```rust
/// # async fn demo() {
/// use moonpool_buggify::hint;
///
/// hint!("entries written, records not synced").await;
/// hint!("leader stepped down", 0.2).await;
/// # }
/// ```
#[macro_export]
macro_rules! hint {
    ($label:literal) => {
        $crate::hint::at($label, $crate::hint::POINT_PROB)
    };
    ($label:literal, $prob:expr) => {
        $crate::hint::at($label, $prob as f64)
    };
}

/// Declare a shard: which machines hold a whole copy of it, and what it
/// must keep. See the [`shard`](mod@shard) module for the model.
///
/// ```rust
/// use moonpool_buggify::shard;
/// use moonpool_buggify::shard::Keep;
///
/// let a = ["10.0.1.1", "10.0.1.2", "10.0.1.3"];
/// let b = ["10.0.1.2", "10.0.1.3", "10.0.1.4"];
/// let c = ["10.0.1.3", "10.0.1.4", "10.0.1.5"];
/// shard!("journal/orders", keep = Keep::Majority, members = a); // the rule once
/// shard!("journal/orders", members = a, next = b); // a move: both sets hold
/// shard!("journal/orders", members = b); // the move is done
/// shard!("journal/orders", sets = [a, b, c]); // three sets hold
/// shard!("journal/orders", members = c, epoch = 7u64); // a call of epoch 7
/// shard!("journal/orders", gone); // the shard is gone
/// ```
///
/// Each call overwrites the last one for that name, unless it gives an
/// `epoch` below the highest epoch the shard saw: the simulator drops such
/// a call. `members` and `next` take any list of addresses (`&str`,
/// `String`, `IpAddr`, `SocketAddr`, [`Replica`](shard::Replica)); `sets`
/// takes a list of such lists. `epoch` takes any value that converts into
/// a `u128` (`u8` to `u128`: a literal needs a suffix, a `usize` a cast),
/// and must only grow over the life of the name in a run. The arguments come in this order: `keep`, then `members`
/// (with `next`) or `sets`, then `repairs`, then `epoch`. Outside a
/// simulation the arguments are not evaluated.
#[macro_export]
macro_rules! shard {
    ($name:expr, gone $(, epoch = $epoch:expr)? $(,)?) => {
        if $crate::shard::is_active() {
            $crate::shard::declare_at($crate::shard::Declaration {
                name: ::std::string::ToString::to_string(&$name),
                keep: None,
                sets: None,
                site: concat!(file!(), ":", line!()),
                repairs: None,
                epoch: $crate::shard!(@epoch $($epoch)?),
            });
        }
    };
    ($name:expr, $(keep = $keep:expr,)? members = $members:expr $(, next = $next:expr)? $(, repairs = $repairs:expr)? $(, epoch = $epoch:expr)? $(,)?) => {
        if $crate::shard::is_active() {
            $crate::shard::declare_at($crate::shard::Declaration {
                name: ::std::string::ToString::to_string(&$name),
                keep: $crate::shard!(@some $($keep)?),
                sets: Some(::std::vec![
                    $crate::shard::replicas($members)
                    $(, $crate::shard::replicas($next))?
                ]),
                site: concat!(file!(), ":", line!()),
                repairs: $crate::shard!(@some $($repairs)?),
                epoch: $crate::shard!(@epoch $($epoch)?),
            });
        }
    };
    ($name:expr, $(keep = $keep:expr,)? sets = $sets:expr $(, repairs = $repairs:expr)? $(, epoch = $epoch:expr)? $(,)?) => {
        if $crate::shard::is_active() {
            $crate::shard::declare_at($crate::shard::Declaration {
                name: ::std::string::ToString::to_string(&$name),
                keep: $crate::shard!(@some $($keep)?),
                sets: Some($crate::shard::replica_sets($sets)),
                site: concat!(file!(), ":", line!()),
                repairs: $crate::shard!(@some $($repairs)?),
                epoch: $crate::shard!(@epoch $($epoch)?),
            });
        }
    };
    (@some) => {
        None
    };
    (@some $value:expr) => {
        Some($value)
    };
    (@epoch) => {
        None
    };
    (@epoch $epoch:expr) => {
        Some(::core::convert::Into::<u128>::into($epoch))
    };
}

/// Declare which record of a shard the bytes of the next writes hold. See
/// the [`record`](mod@record) module for the model.
///
/// ```rust
/// use moonpool_buggify::record;
///
/// // Slot 43 of the shard: its identity and its data.
/// record!("journal/orders", 43, [("j/0001.hint", 128..192), ("j/0001.data", 4096..8192)]);
/// ```
///
/// The locations are any list of `(path, bytes)`, with a path that is
/// `AsRef<Path>` and `bytes` a `Range<u64>`. Say it just before the writes
/// of those bytes: each location takes its key when the write that covers
/// it lands. Outside a simulation the arguments are not evaluated.
///
/// A record that also holds other records of the shard says which, with
/// `stands` ([`Stands`](crate::record::Stands)): a snapshot of slots 0 to 42
/// that the code then deletes is
/// `record!(shard, id, locations, stands = Stands::For(0..43))`. Damage in
/// it costs the machine's copy of each of them.
#[macro_export]
macro_rules! record {
    ($shard:expr, $id:expr, $locations:expr $(,)?) => {
        $crate::record!(
            $shard,
            $id,
            $locations,
            stands = $crate::record::Stands::Itself
        )
    };
    ($shard:expr, $id:expr, $locations:expr, stands = $stands:expr $(,)?) => {
        if $crate::record::is_active() {
            $crate::record::declare_at($crate::record::Record {
                shard: ::std::string::ToString::to_string(&$shard),
                id: $id,
                locations: $crate::record::locations($locations),
                stands: $stands,
                site: concat!(file!(), ":", line!()),
            });
        }
    };
}

/// `Some(i)` with `i` drawn in `0..n` when this site is active and fires,
/// `None` otherwise (and always outside a simulation). For a site that
/// overrides a choice: a column, a row, a target.
#[macro_export]
macro_rules! buggify_pick {
    ($prob:expr, $n:expr) => {
        $crate::buggify_pick_internal($prob as f64, $n, concat!(file!(), ":", line!()))
    };
}

/// `Some(v)` with `v` drawn in `range` (a `Range<u64>`) when this site is
/// active and fires, `None` otherwise (and always outside a simulation).
/// For a site that stretches a value: a delay, a count.
#[macro_export]
macro_rules! buggify_range {
    ($prob:expr, $range:expr) => {
        $crate::buggify_range_internal($prob as f64, $range, concat!(file!(), ":", line!()))
    };
}

/// Internal implementation backing [`buggify_pick!`]: one draw more than
/// [`buggify_internal`] when it fires, none for `n == 0`.
#[must_use]
pub fn buggify_pick_internal(prob: f64, n: usize, location: &'static str) -> Option<usize> {
    let n = u64::try_from(n).unwrap_or(u64::MAX);
    if n == 0 || !buggify_internal(prob, location) {
        return None;
    }
    usize::try_from(scale(draw(), n)).ok()
}

/// One draw from the installed random source (`0.0` without one).
fn draw() -> f64 {
    with_state(|state| state.random_source.map_or(0.0, |random| random()))
}

/// `x` as the nearest `f64`. The conversion is exact up to 2^53 and
/// monotonic above it.
fn to_f64(x: u64) -> f64 {
    let high = u32::try_from(x >> 32).unwrap_or(u32::MAX);
    let low = u32::try_from(x & 0xffff_ffff).unwrap_or(u32::MAX);
    f64::from(high) * 4_294_967_296.0 + f64::from(low)
}

/// The index `i` in `0..n` whose share `[i/n, (i+1)/n)` holds `draw`, a
/// value in `[0, 1)`: a binary search, so no float-to-integer cast.
///
/// The search finds the smallest `i` with `draw < (i + 1) / n`, so for each
/// `n` up to `u32::MAX` it gives the same index as the earlier search over
/// `u32`, and seeds do not move.
fn scale(draw: f64, n: u64) -> u64 {
    let (mut low, mut high) = (0, n - 1);
    let n = to_f64(n);
    while low < high {
        let mid = low + (high - low) / 2;
        if draw < to_f64(mid + 1) / n {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    low
}

/// Internal implementation backing [`buggify_range!`]: one draw more than
/// [`buggify_internal`] when it fires, none for an empty range. The whole
/// range can be drawn, also when its span is larger than `u32::MAX`.
#[must_use]
pub fn buggify_range_internal(
    prob: f64,
    range: std::ops::Range<u64>,
    location: &'static str,
) -> Option<u64> {
    if range.is_empty() || !buggify_internal(prob, location) {
        return None;
    }
    Some(range.start + scale(draw(), range.end - range.start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Deterministic test source: a simple counter-driven sequence.
        static TEST_DRAWS: Cell<u64> = const { Cell::new(0) };
    }

    /// Test random source: cycles deterministically through [0.0, 1.0).
    fn test_source() -> f64 {
        let n = TEST_DRAWS.with(|c| {
            let n = c.get();
            c.set(n + 1);
            n
        });
        // Multiplicative hash into [0, 1), deterministic per draw index. The
        // shift leaves 32 bits, so the u32 conversion is lossless.
        let bits = u32::try_from(n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32)
            .expect("shifted value fits in u32");
        f64::from(bits) / 4_294_967_296.0
    }

    /// Run `f` with the test source installed and buggify enabled at
    /// `activation_prob`, then disable buggify and remove the source.
    fn with_test_source<R>(activation_prob: f64, f: impl FnOnce() -> R) -> R {
        TEST_DRAWS.with(|c| c.set(0));
        set_random_source(test_source);
        buggify_init(activation_prob);
        let out = f();
        buggify_reset();
        clear_random_source();
        out
    }

    #[test]
    fn simulated_only_while_enabled_with_a_source() {
        buggify_reset();
        clear_random_source();
        assert!(!is_simulated());
        with_test_source(0.5, || assert!(is_simulated()));
        assert!(!is_simulated());
    }

    #[test]
    fn a_pick_stays_in_range_and_is_inert_outside_a_simulation() {
        buggify_reset();
        assert_eq!(crate::buggify_pick!(1.0, 4), None);
        assert_eq!(crate::buggify_range!(1.0, 10..20), None);
        with_test_source(1.0, || {
            for _ in 0..200 {
                if let Some(i) = crate::buggify_pick!(1.0, 4) {
                    assert!(i < 4);
                }
                if let Some(v) = crate::buggify_range!(1.0, 10..20) {
                    assert!((10..20).contains(&v));
                }
            }
            assert_eq!(crate::buggify_pick!(1.0, 0), None);
            assert_eq!(crate::buggify_range!(1.0, 5..5), None);
        });
    }

    /// The search over `u32` that `scale` replaced, as a reference.
    fn scale_u32(draw: f64, n: u32) -> u32 {
        let (mut low, mut high) = (0, n - 1);
        while low < high {
            let mid = low + (high - low) / 2;
            if draw < f64::from(mid + 1) / f64::from(n) {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        low
    }

    /// For each span that fits in `u32`, the result does not change, so
    /// seeds do not move.
    #[test]
    fn scale_matches_the_u32_search() {
        for n in [
            1,
            2,
            3,
            7,
            10,
            1_000,
            65_537,
            1 << 31,
            u32::MAX - 1,
            u32::MAX,
        ] {
            TEST_DRAWS.with(|c| c.set(0));
            for draw in (0..500)
                .map(|_| test_source())
                .chain([0.0, 0.5, 0.999_999_999])
            {
                assert_eq!(scale(draw, u64::from(n)), u64::from(scale_u32(draw, n)));
            }
        }
    }

    /// A span above `u32::MAX` reaches its top part (#475 (`buggify_range!`
    /// capped at `start + u32::MAX`)).
    #[test]
    fn scale_covers_spans_above_u32() {
        let span = 10_000_000_000_u64;
        assert_eq!(scale(0.0, span), 0);
        assert_eq!(scale(1.05e-9, span), 10);
        let top = scale(0.999_999, span);
        assert!((9_999_989_999..=9_999_990_000).contains(&top), "{top}");
        assert_eq!(scale(0.999_999_999_999_999_9, span), span - 1);

        let wide = u64::from(u32::MAX);
        assert_eq!(scale(0.999_999_999_999_999_9, wide), wide - 1);
        assert_eq!(scale(0.999_999_999_999_999_9, wide + 1), wide);
        assert!(scale(0.999_999_999_999_999_9, u64::MAX) > u64::MAX - (1 << 12));
    }

    /// The draw that returns 0.999999 every time.
    fn high_source() -> f64 {
        0.999_999
    }

    #[test]
    fn a_range_above_u32_reaches_its_top() {
        set_random_source(high_source);
        buggify_init(1.0);
        let value = crate::buggify_range!(1.0, 0..10_000_000_000);
        buggify_reset();
        clear_random_source();
        let value = value.expect("site is active and fires");
        assert!(value > u64::from(u32::MAX), "{value}");
        assert!((9_999_989_999..=9_999_990_000).contains(&value), "{value}");
    }

    #[test]
    fn scale_covers_every_index() {
        assert_eq!(scale(0.0, 1), 0);
        assert_eq!(scale(0.0, 4), 0);
        assert_eq!(scale(0.25, 4), 1);
        assert_eq!(scale(0.999, 4), 3);
    }

    #[test]
    fn disabled_by_default_is_inert() {
        buggify_reset();
        clear_random_source();
        for _ in 0..10 {
            assert!(!buggify_internal(1.0, "inert"));
        }
    }

    #[test]
    fn enabled_without_source_is_inert() {
        clear_random_source();
        buggify_init(1.0);
        assert!(!buggify_internal(1.0, "no_source"));
        buggify_reset();
    }

    #[test]
    fn activation_decision_is_consistent() {
        with_test_source(0.5, || {
            let location = "consistent_location";
            let first = buggify_internal(1.0, location);
            let second = buggify_internal(1.0, location);
            // With prob=1.0 the outcome equals the activation decision, which is
            // made once per location.
            assert_eq!(first, second);
        });
    }

    #[test]
    fn sequences_replay_deterministically() {
        let run = || {
            with_test_source(0.5, || {
                (0..5)
                    .map(|i| {
                        let location = Box::leak(format!("loc_{i}").into_boxed_str());
                        buggify_internal(0.5, location)
                    })
                    .collect::<Vec<bool>>()
            })
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn always_active_always_fires() {
        let fired = with_test_source(1.0, || (0..20).any(|_| buggify_internal(1.0, "always")));
        assert!(fired, "activation 1.0 + prob 1.0 must fire");
    }

    #[test]
    fn a_named_location_follows_its_set_activation_whatever_its_draw() {
        with_test_source(0.0, || {
            // Activation 0.0: no location activates on its own.
            assert!(!crate::buggify_named!("unforced", 1.0));
            set_activation("forced", true);
            for _ in 0..20 {
                assert!(crate::buggify_named!("forced", 1.0));
            }
            // A new run clears the decision.
            buggify_init(0.0);
            assert!(!crate::buggify_named!("forced", 1.0));
        });
        with_test_source(1.0, || {
            // Activation 1.0: every location activates on its own, unless
            // the harness turned it off.
            set_activation("suppressed", false);
            for _ in 0..20 {
                assert!(!crate::buggify_named!("suppressed", 1.0));
            }
        });
    }

    #[test]
    fn a_named_location_is_silent_in_the_recovery_tail() {
        with_test_source(1.0, || {
            set_activation("tail", true);
            assert!(crate::buggify_named!("tail", 1.0));
            buggify_enter_recovery();
            assert!(!crate::buggify_named!("tail", 1.0));
        });
    }

    #[test]
    fn inert_outside_a_simulation() {
        buggify_reset();
        set_activation("outside", true);
        assert!(!crate::buggify_named!("outside", 1.0));
        buggify_reset();
    }

    #[test]
    fn reset_disables_firing() {
        with_test_source(1.0, || {
            assert!(buggify_internal(1.0, "reset_case"));
            buggify_reset();
            assert!(!buggify_internal(1.0, "reset_case"));
        });
    }

    #[test]
    fn recovery_silences_fault_sites_only() {
        with_test_source(1.0, || {
            assert!(crate::buggify_fault_with_prob!(1.0));
            buggify_enter_recovery();
            assert!(buggify_is_recovering());
            assert!(!crate::buggify_fault_with_prob!(1.0));
            assert!(crate::buggify_with_prob!(1.0), "ordinary sites keep firing");
            buggify_init(1.0);
            assert!(
                !buggify_is_recovering(),
                "a new run starts outside recovery"
            );
            assert!(crate::buggify_fault_with_prob!(1.0));
        });
    }

    #[test]
    fn macros_share_crate_state() {
        with_test_source(1.0, || {
            // buggify! fires at 25% per call; over many calls it must fire.
            assert!(
                (0..100).any(|_| crate::buggify!()),
                "macro must observe enabled state"
            );
            assert!(crate::buggify_with_prob!(1.0));
            buggify_reset();
            assert!((0..100).all(|_| !crate::buggify!()));
            assert!(!crate::buggify_with_prob!(1.0));
        });
    }
}
