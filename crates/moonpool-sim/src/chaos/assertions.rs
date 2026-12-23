//! Antithesis-style assertion macros and result tracking for simulation testing.
//!
//! This module provides 9 assertion macros for testing distributed system
//! properties. Assertions are tracked by `moonpool-assertions` (a dependency-free
//! accounting layer). When the `exploration` feature is on, that table lives in
//! `MAP_SHARED` memory so counts are visible across forked exploration timelines;
//! otherwise it is a plain heap table — the macros behave identically either way.
//!
//! Following the Antithesis principle: **assertions never crash your program**.
//! Always-type assertions log violations at ERROR level and record them via a
//! thread-local flag, allowing the simulation to continue running and discover
//! cascading failures. The simulation runner checks `has_always_violations()`
//! after each iteration to report failures through the normal result pipeline.
//!
//! # Assertion Kinds
//!
//! | Macro | Tracks | Panics | Forks |
//! |-------|--------|--------|-------|
//! | `assert_always!` | yes | no | no |
//! | `assert_always_or_unreachable!` | yes | no | no |
//! | `assert_sometimes!` | yes | no | on first success |
//! | `assert_reachable!` | yes | no | on first reach |
//! | `assert_unreachable!` | yes | no | no |
//! | `assert_always_less_than_or_equal_to!` | yes | no | no |
//! | `assert_sometimes_greater_than!` | yes | no | on watermark improvement |
//! | `assert_sometimes_all!` | yes | no | on frontier advance |
//! | `assert_sometimes_each!` | yes | no | on discovery/quality |

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

// =============================================================================
// Thread-local violation tracking (Antithesis-style: never panic)
// =============================================================================

thread_local! {
    /// The message of each always-type assertion violated during this
    /// iteration: the runner reports them per seed
    /// ([`SimulationReport::seed_violations`](crate::SimulationReport::seed_violations)).
    static ALWAYS_VIOLATIONS: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    /// When set, the next call to [`reset_assertion_results`] is skipped.
    /// Used by multi-seed runs to prevent `SimWorld::create` from zeroing
    /// assertion state that the between-seed reset already handled (a selective
    /// reset under exploration, or accumulation without it).
    static SKIP_NEXT_ASSERTION_RESET: Cell<bool> = const { Cell::new(false) };

    /// Whether other threads account into this thread's assertion table
    /// (`share_table`).
    static TABLE_SHARED: Cell<bool> = const { Cell::new(false) };
    /// The first always-type violation of this iteration and the simulated
    /// time it happened at, in milliseconds.
    static FIRST_VIOLATION: RefCell<Option<(String, u64)>> = const { RefCell::new(None) };
    /// The simulated time the runner last pushed, in milliseconds: the time
    /// a violation recorded now happens at.
    static VIOLATION_CLOCK_MS: Cell<u64> = const { Cell::new(0) };
    /// Whether the runner is in its checks (the shard rule, the invariants)
    /// after a drain of the faults, rather than in a task poll.
    static IN_CHECKS: Cell<bool> = const { Cell::new(false) };
    /// How the first violation is placed in the fault timeline.
    static VIOLATION_WINDOW: Cell<ViolationWindow> = const { Cell::new(ViolationWindow::None) };
}

/// Where the first violation sits among the faults the runner drains into
/// the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViolationWindow {
    /// No violation yet, or one in the checks: its time places it.
    None,
    /// A violation in a task poll, whose faults the next drain brings in.
    Open,
    /// The drain after the violation ended at this timeline length.
    Closed(u64),
}

/// Mark that the runner is (or is no longer) in its checks after a drain.
pub(crate) fn set_in_checks(in_checks: bool) {
    IN_CHECKS.with(|flag| flag.set(in_checks));
}

/// Close the window of a violation from a task poll at the end of the
/// drain that follows it: `timeline_len` events precede the cut.
pub(crate) fn close_violation_window(timeline_len: usize) {
    VIOLATION_WINDOW.with(|window| {
        if window.get() == ViolationWindow::Open {
            window.set(ViolationWindow::Closed(
                u64::try_from(timeline_len).unwrap_or(u64::MAX),
            ));
        }
    });
}

/// The timeline length at the end of the drain that followed the first
/// violation, when it came from a task poll: every fault before it is at or
/// before the violation, also when a CPU charge put its time a little later.
pub(crate) fn violation_cut() -> Option<u64> {
    match VIOLATION_WINDOW.with(Cell::get) {
        ViolationWindow::Closed(len) => Some(len),
        ViolationWindow::None | ViolationWindow::Open => None,
    }
}

/// Set the simulated time, in milliseconds, that a violation recorded from
/// now on is stamped with. The runner pushes it after every step.
pub(crate) fn set_violation_clock_ms(ms: u64) {
    VIOLATION_CLOCK_MS.with(|clock| clock.set(ms));
}

/// The first always-type assertion violated during this iteration, with the
/// simulated time in milliseconds when it was first violated.
#[must_use]
pub fn first_always_violation() -> Option<(String, u64)> {
    FIRST_VIOLATION.with(|first| first.borrow().clone())
}

/// Record that the always-type assertion `msg` was violated during this
/// iteration.
///
/// Called by always-type macros instead of panicking. The simulation runner
/// checks `has_always_violations()` after each iteration to report failures,
/// and names each violated message next to the seed.
pub fn record_always_violation(msg: impl AsRef<str>) {
    let msg = msg.as_ref();
    ALWAYS_VIOLATIONS.with(|violations| {
        let mut violations = violations.borrow_mut();
        if !violations.contains(msg) {
            violations.insert(msg.to_owned());
        }
    });
    FIRST_VIOLATION.with(|first| {
        let mut first = first.borrow_mut();
        if first.is_none() {
            *first = Some((msg.to_owned(), VIOLATION_CLOCK_MS.with(Cell::get)));
            if !IN_CHECKS.with(Cell::get) {
                VIOLATION_WINDOW.with(|window| window.set(ViolationWindow::Open));
            }
        }
    });
}

/// Forget this iteration's violations. Must be called at the start of each iteration.
pub fn reset_always_violations() {
    ALWAYS_VIOLATIONS.with(|violations| violations.borrow_mut().clear());
    FIRST_VIOLATION.with(|first| first.borrow_mut().take());
    VIOLATION_CLOCK_MS.with(|clock| clock.set(0));
    VIOLATION_WINDOW.with(|window| window.set(ViolationWindow::None));
    IN_CHECKS.with(|flag| flag.set(false));
}

/// Check whether any always-type assertion was violated during this iteration.
#[must_use]
pub fn has_always_violations() -> bool {
    ALWAYS_VIOLATIONS.with(|violations| !violations.borrow().is_empty())
}

/// The message of each always-type assertion violated during this
/// iteration, sorted and without duplicates.
#[must_use]
pub fn always_violations() -> Vec<String> {
    ALWAYS_VIOLATIONS.with(|violations| violations.borrow().iter().cloned().collect())
}

/// Statistics for a tracked assertion.
///
/// Records the total number of times an assertion was checked and how many
/// times it succeeded, enabling calculation of success rates for probabilistic
/// properties in distributed systems.
#[derive(Debug, Clone, PartialEq)]
pub struct AssertionStats {
    /// Total number of times this assertion was evaluated
    pub total_checks: usize,
    /// Number of times the assertion condition was true
    pub successes: usize,
}

impl AssertionStats {
    /// Create new assertion statistics starting at zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            total_checks: 0,
            successes: 0,
        }
    }

    /// Calculate the success rate as a percentage (0.0 to 100.0).
    ///
    /// Returns 0.0 if no checks have been performed yet.
    #[must_use]
    pub fn success_rate(&self) -> f64 {
        if self.total_checks == 0 {
            0.0
        } else {
            let successes_u32 = u32::try_from(self.successes).unwrap_or(u32::MAX);
            let total_u32 = u32::try_from(self.total_checks).unwrap_or(u32::MAX);
            (f64::from(successes_u32) / f64::from(total_u32)) * 100.0
        }
    }

    /// Record a new assertion check with the given result.
    ///
    /// Increments `total_checks` and successes (if the result was true).
    pub fn record(&mut self, success: bool) {
        self.total_checks += 1;
        if success {
            self.successes += 1;
        }
    }
}

impl Default for AssertionStats {
    fn default() -> Self {
        Self::new()
    }
}

// =============================================================================
// Details formatting (log-only, never stored in shared memory)
// =============================================================================

/// Convert an operand of a numeric assertion macro.
///
/// `i128` holds every value of every integer type up to 64 bits, so two
/// different operands stay different. A `u128` above `i128::MAX` becomes
/// `i128::MAX`.
pub fn to_i128_saturating<T>(value: T) -> i128
where
    T: TryInto<i128>,
{
    value.try_into().unwrap_or(i128::MAX)
}

/// Convert a key of `assert_sometimes_each!`.
///
/// Accepts any integer type that implements [`TryInto<i64>`]. Falls back to
/// `i64::MAX` when the value is out of range.
pub fn to_i64_saturating<T>(value: T) -> i64
where
    T: TryInto<i64>,
{
    value.try_into().unwrap_or(i64::MAX)
}

/// Format a list of named values for assertion failure messages, as
/// `key1=val1, key2=val2, ...`.
pub fn format_details(pairs: &[(&str, &dyn std::fmt::Display)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

// =============================================================================
// Thin backing wrappers (for $crate:: macro hygiene)
// =============================================================================

/// Boolean assertion backing wrapper.
///
/// Delegates to `moonpool_assertions::assertion_bool`.
/// Accepts both `&str` and `String` message arguments.
pub fn on_assertion_bool(
    msg: impl AsRef<str>,
    condition: bool,
    kind: moonpool_assertions::AssertKind,
    must_hit: bool,
) {
    moonpool_assertions::assertion_bool(kind, must_hit, condition, msg.as_ref());
}

/// Numeric assertion backing wrapper.
///
/// Delegates to `moonpool_assertions::assertion_numeric`.
/// Accepts both `&str` and `String` message arguments.
pub fn on_assertion_numeric(
    msg: impl AsRef<str>,
    value: i128,
    cmp: moonpool_assertions::AssertCmp,
    threshold: i128,
    kind: moonpool_assertions::AssertKind,
    maximize: bool,
) {
    moonpool_assertions::assertion_numeric(kind, cmp, maximize, value, threshold, msg.as_ref());
}

/// Compound boolean assertion backing wrapper.
///
/// Delegates to `moonpool_assertions::assertion_sometimes_all`.
pub fn on_assertion_sometimes_all(msg: impl AsRef<str>, named_bools: &[(&str, bool)]) {
    moonpool_assertions::assertion_sometimes_all(msg.as_ref(), named_bools);
}

/// Notify the exploration framework of a per-value bucketed assertion.
///
/// This delegates to moonpool-explorer's `EachBucket` infrastructure for
/// fork-based exploration with identity keys and quality watermarks.
pub fn on_sometimes_each(msg: &str, keys: &[(&str, i64)], quality: &[(&str, i64)]) {
    moonpool_assertions::assertion_sometimes_each(msg, keys, quality);
}

// =============================================================================
// Shared-memory-based result collection
// =============================================================================

/// The name under which the report shows each slot, in slot order.
///
/// A slot keeps only the first 63 bytes of its message, but its identity is
/// the hash of the full message. So two sites can show the same text. The
/// name is that text, with `…` when the message was cut, and with
/// ` #<hash>` (the low 32 bits of the hash in hex) when another slot shows
/// the same text. Each slot gets a different name.
#[must_use]
pub fn slot_names(slots: &[moonpool_assertions::AssertionSlotSnapshot]) -> Vec<String> {
    let shown: Vec<String> = slots
        .iter()
        .map(|slot| {
            if moonpool_assertions::msg_hash(&slot.msg) == slot.msg_hash {
                slot.msg.clone()
            } else {
                format!("{}…", slot.msg)
            }
        })
        .collect();
    let mut uses: BTreeMap<&str, usize> = BTreeMap::new();
    for name in &shown {
        *uses.entry(name.as_str()).or_default() += 1;
    }
    shown
        .iter()
        .zip(slots)
        .map(|(name, slot)| {
            if uses[name.as_str()] > 1 {
                format!("{name} #{:08x}", slot.msg_hash & 0xffff_ffff)
            } else {
                name.clone()
            }
        })
        .collect()
}

/// Get current assertion statistics for all tracked assertions.
///
/// Reads from shared memory assertion slots. Returns a snapshot of assertion
/// results for reporting and validation, keyed by [`slot_names`].
#[must_use]
pub fn assertion_results() -> BTreeMap<String, AssertionStats> {
    let slots = moonpool_assertions::assertion_read_all();
    let mut results = BTreeMap::new();

    for (slot, name) in slots.iter().zip(slot_names(&slots)) {
        let total =
            usize::try_from(slot.pass_count.saturating_add(slot.fail_count)).unwrap_or(usize::MAX);
        if total == 0 {
            continue;
        }
        results.insert(
            name,
            AssertionStats {
                total_checks: total,
                successes: usize::try_from(slot.pass_count).unwrap_or(usize::MAX),
            },
        );
    }

    results
}

/// Request that the next call to [`reset_assertion_results`] be skipped.
///
/// Used by multi-seed and exploration runs: the between-run reset preserves
/// cumulative pass/fail counts and discovery latches, so the full zero in
/// `SimWorld::create` must be suppressed.
pub fn skip_next_assertion_reset() {
    SKIP_NEXT_ASSERTION_RESET.with(|c| c.set(true));
}

/// Reset all assertion statistics.
///
/// Zeros the shared memory assertion table unless a skip was requested via
/// [`skip_next_assertion_reset`], or other threads account into the table
/// (`share_table`). Should be called before each simulation
/// run to ensure clean state between consecutive simulations.
pub fn reset_assertion_results() {
    let skip = SKIP_NEXT_ASSERTION_RESET.with(|c| {
        let v = c.get();
        c.set(false); // always consume the flag
        v
    });
    if !skip && !TABLE_SHARED.with(Cell::get) {
        moonpool_assertions::reset();
    }
}

/// While it lives, the assertion table of this thread is one that several
/// threads account into, so [`reset_assertion_results`] leaves it alone.
#[derive(Debug)]
pub(crate) struct SharedTable(());

/// Say that several threads account into this thread's assertion table.
pub(crate) fn share_table() -> SharedTable {
    TABLE_SHARED.with(|shared| shared.set(true));
    SharedTable(())
}

impl Drop for SharedTable {
    fn drop(&mut self) {
        TABLE_SHARED.with(|shared| shared.set(false));
    }
}

/// Violations of the accounting itself rather than of any one assertion:
/// evaluations the tables dropped, and slots or buckets a second, mismatched
/// call site reached.
fn table_integrity_violations(
    slots: &[moonpool_assertions::AssertionSlotSnapshot],
    names: &[String],
    always_violations: &mut Vec<String>,
) {
    let dropped_allocations = moonpool_assertions::assertion_dropped_allocations();
    if dropped_allocations > 0 {
        always_violations.push(format!(
            "assertion slot table dropped {dropped_allocations} evaluations (table full, or a slot never finished initializing)"
        ));
    }

    let dropped_buckets = moonpool_assertions::each_bucket_dropped_allocations();
    if dropped_buckets > 0 {
        always_violations.push(format!(
            "each-bucket table dropped {dropped_buckets} sometimes_each observations (table full, or a bucket never finished initializing)"
        ));
    }

    // A slot or bucket reached by a second call site that does not match it
    // (another kind, another watermark direction, or a colliding message or
    // key set) was not accounted: report it rather than evaluating one site
    // under the other's contract.
    for (_, name) in slots.iter().zip(names).filter(|(slot, _)| slot.conflicted) {
        always_violations.push(format!(
            "assertion '{name}' is shared by call sites of different kinds or by a colliding message"
        ));
    }
    for bucket in moonpool_assertions::each_bucket_read_all()
        .iter()
        .filter(|bucket| bucket.conflicted != 0)
    {
        always_violations.push(format!(
            "assert_sometimes_each!('{}') bucket {:?} collides with another key set",
            bucket.msg_str(),
            &bucket.key_values[..usize::from(bucket.num_keys)]
        ));
    }
}

/// Validate all assertion contracts based on their kind.
///
/// Returns two vectors:
/// - **`always_violations`**: Definite bugs — always-type assertions that failed,
///   or unreachable code that was reached.  Safe to check with any iteration count.
/// - **`coverage_violations`**: Statistical — sometimes-type assertions that were
///   never satisfied, or reachable code that was never reached.  Only meaningful
///   with enough iterations for statistical coverage.
#[must_use]
pub fn validate_assertion_contracts() -> (Vec<String>, Vec<String>) {
    let mut always_violations = Vec::new();
    let mut coverage_violations = Vec::new();
    let slots = moonpool_assertions::assertion_read_all();

    let names = slot_names(&slots);
    table_integrity_violations(&slots, &names, &mut always_violations);

    for (slot, name) in slots.iter().zip(&names) {
        let total = slot.pass_count.saturating_add(slot.fail_count);
        let kind = moonpool_assertions::AssertKind::from_u8(slot.kind);

        match kind {
            Some(moonpool_assertions::AssertKind::Always) => {
                if slot.fail_count > 0 {
                    always_violations.push(format!(
                        "assert_always!('{name}') failed {} times out of {}",
                        slot.fail_count, total
                    ));
                }
                if slot.must_hit != 0 && total == 0 {
                    always_violations.push(format!("assert_always!('{name}') was never reached"));
                }
            }
            Some(moonpool_assertions::AssertKind::AlwaysOrUnreachable) if slot.fail_count > 0 => {
                always_violations.push(format!(
                    "assert_always_or_unreachable!('{name}') failed {} times out of {}",
                    slot.fail_count, total
                ));
            }
            Some(
                moonpool_assertions::AssertKind::Sometimes
                | moonpool_assertions::AssertKind::NumericSometimes,
            ) if total == 0 => {
                // Only a declared site has a slot with no evaluation.
                coverage_violations.push(format!("'{name}' was never reached"));
            }
            Some(moonpool_assertions::AssertKind::Sometimes)
                if total > 0 && slot.pass_count == 0 =>
            {
                coverage_violations.push(format!(
                    "assert_sometimes!('{name}') has 0% success rate ({total} checks)"
                ));
            }
            Some(moonpool_assertions::AssertKind::Reachable) if slot.pass_count == 0 => {
                coverage_violations.push(format!("assert_reachable!('{name}') was never reached"));
            }
            Some(moonpool_assertions::AssertKind::Unreachable) if slot.pass_count > 0 => {
                always_violations.push(format!(
                    "assert_unreachable!('{name}') was reached {} times",
                    slot.pass_count
                ));
            }
            Some(moonpool_assertions::AssertKind::NumericAlways) => {
                if slot.fail_count > 0 {
                    always_violations.push(format!(
                        "numeric assert_always ('{name}') failed {} times out of {}",
                        slot.fail_count, total
                    ));
                }
                if slot.must_hit != 0 && total == 0 {
                    always_violations.push(format!(
                        "numeric assert_always ('{name}') was never reached"
                    ));
                }
            }
            Some(moonpool_assertions::AssertKind::NumericSometimes)
                if total > 0 && slot.pass_count == 0 =>
            {
                coverage_violations.push(format!(
                    "numeric assert_sometimes ('{name}') has 0% success rate ({total} checks)"
                ));
            }
            Some(moonpool_assertions::AssertKind::BooleanSometimesAll)
                if slot.frontier_target > 0 && slot.frontier < slot.frontier_target =>
            {
                coverage_violations.push(format!(
                    "assert_sometimes_all!('{name}') reached frontier {}/{}",
                    slot.frontier, slot.frontier_target
                ));
            }
            Some(
                moonpool_assertions::AssertKind::AlwaysOrUnreachable
                | moonpool_assertions::AssertKind::Sometimes
                | moonpool_assertions::AssertKind::Reachable
                | moonpool_assertions::AssertKind::Unreachable
                | moonpool_assertions::AssertKind::NumericSometimes
                | moonpool_assertions::AssertKind::BooleanSometimesAll,
            )
            | None => {}
        }
    }

    (always_violations, coverage_violations)
}

// =============================================================================
// Assertion Macros
// =============================================================================

/// Assert that a condition is always true.
///
/// A violation fails the seed at the end of the iteration. The optional
/// third argument prints details with the violation:
///
/// ```rust
/// use moonpool_sim::assert_always;
///
/// let (acked, durable) = (7_u64, 7_u64);
/// assert_always!(durable >= acked, "no acknowledged write is lost");
/// assert_always!(durable >= acked, "no acknowledged write is lost", {
///     "acked" => acked,
///     "durable" => durable,
/// });
/// ```
///
/// Tracks pass/fail in the assertion table (shared memory under the
/// `exploration` feature, so forked timelines count too).
/// Does **not** panic — records the violation via `record_always_violation()`
/// and logs at ERROR level with the seed, following the Antithesis principle
/// that assertions never crash the program.
#[macro_export]
macro_rules! assert_always {
    ($condition:expr, $message:literal $(, { $($key:expr => $val:expr),+ $(,)? })?) => {{
        $crate::__declare_site!(Always, true, false, $message);
        $crate::assert_always!($condition, ($message) $(, { $($key => $val),+ })?)
    }};
    ($condition:expr, $message:expr) => {{
        let __msg = $message;
        let cond = $condition;
        $crate::chaos::assertions::on_assertion_bool(
            &__msg,
            cond,
            $crate::chaos::assertions::_re_export::AssertKind::Always,
            true,
        );
        if !cond {
            $crate::chaos::assertions::record_always_violation(&__msg);
        }
    }};
    ($condition:expr, $message:expr, { $($key:expr => $val:expr),+ $(,)? }) => {{
        let __msg = $message;
        let cond = $condition;
        $crate::chaos::assertions::on_assertion_bool(
            &__msg,
            cond,
            $crate::chaos::assertions::_re_export::AssertKind::Always,
            true,
        );
        if !cond {
            $crate::chaos::assertions::record_always_violation(&__msg);
            eprintln!(
                "[ASSERTION FAILED] {} (seed={}) | {}",
                __msg,
                $crate::current_sim_seed(),
                $crate::chaos::assertions::format_details(
                    &[ $(($key, &$val as &dyn std::fmt::Display)),+ ]
                )
            );
        }
    }};
}

/// Assert that a condition is always true when reached, but the code path
/// need not be reached. Does not panic if never evaluated.
///
/// Does **not** panic on failure — records the violation and logs at ERROR level.
#[macro_export]
macro_rules! assert_always_or_unreachable {
    ($condition:expr, $message:expr) => {{
        let __msg = $message;
        let cond = $condition;
        $crate::chaos::assertions::on_assertion_bool(
            &__msg,
            cond,
            $crate::chaos::assertions::_re_export::AssertKind::AlwaysOrUnreachable,
            false,
        );
        if !cond {
            $crate::chaos::assertions::record_always_violation(&__msg);
        }
    }};
    ($condition:expr, $message:expr, { $($key:expr => $val:expr),+ $(,)? }) => {{
        let __msg = $message;
        let cond = $condition;
        $crate::chaos::assertions::on_assertion_bool(
            &__msg,
            cond,
            $crate::chaos::assertions::_re_export::AssertKind::AlwaysOrUnreachable,
            false,
        );
        if !cond {
            $crate::chaos::assertions::record_always_violation(&__msg);
            eprintln!(
                "[ASSERTION FAILED] {} (seed={}) | {}",
                __msg,
                $crate::current_sim_seed(),
                $crate::chaos::assertions::format_details(
                    &[ $(($key, &$val as &dyn std::fmt::Display)),+ ]
                )
            );
        }
    }};
}

/// Assert a condition that should sometimes be true, tracking stats and triggering exploration.
///
/// Does not panic. Its first success creates a replay anchor for exploration.
#[macro_export]
macro_rules! assert_sometimes {
    ($condition:expr, $message:literal) => {{
        $crate::__declare_site!(Sometimes, true, false, $message);
        $crate::assert_sometimes!($condition, ($message))
    }};
    ($condition:expr, $message:expr) => {{
        $crate::chaos::assertions::on_assertion_bool(
            &$message,
            $condition,
            $crate::chaos::assertions::_re_export::AssertKind::Sometimes,
            true,
        );
    }};
}

/// Assert that a code path is reachable (should be reached at least once).
///
/// Does not panic. Its first reach creates a replay anchor for exploration.
#[macro_export]
macro_rules! assert_reachable {
    ($message:literal) => {{
        $crate::__declare_site!(Reachable, true, false, $message);
        $crate::assert_reachable!(($message))
    }};
    ($message:expr) => {{
        $crate::chaos::assertions::on_assertion_bool(
            &$message,
            true,
            $crate::chaos::assertions::_re_export::AssertKind::Reachable,
            true,
        );
    }};
}

/// Assert that a code path should never be reached.
///
/// Does **not** panic — records the violation and logs at ERROR level.
/// Tracks in shared memory for reporting.
#[macro_export]
macro_rules! assert_unreachable {
    ($message:expr) => {{
        let __msg = $message;
        $crate::chaos::assertions::on_assertion_bool(
            &__msg,
            true,
            $crate::chaos::assertions::_re_export::AssertKind::Unreachable,
            false,
        );
        $crate::chaos::assertions::record_always_violation(&__msg);
    }};
    ($message:expr, { $($key:expr => $val:expr),+ $(,)? }) => {{
        let __msg = $message;
        $crate::chaos::assertions::on_assertion_bool(
            &__msg,
            true,
            $crate::chaos::assertions::_re_export::AssertKind::Unreachable,
            false,
        );
        $crate::chaos::assertions::record_always_violation(&__msg);
        eprintln!(
            "[ASSERTION FAILED] {} | {}",
            __msg,
            $crate::chaos::assertions::format_details(
                &[ $(($key, &$val as &dyn std::fmt::Display)),+ ]
            )
        );
    }};
}

/// Expansion of an `assert_always_*` numeric comparison:
/// record the evaluation with its comparison and maximize direction, and on
/// failure record the violation (printing the details when given).
#[doc(hidden)]
#[macro_export]
macro_rules! __assert_always_numeric {
    ($cmp:ident, $op:tt, $maximize:expr, $val:expr, $thresh:expr, $message:expr) => {{
        let __msg = $message;
        let __v = $crate::chaos::assertions::to_i128_saturating($val);
        let __t = $crate::chaos::assertions::to_i128_saturating($thresh);
        $crate::chaos::assertions::on_assertion_numeric(
            &__msg,
            __v,
            $crate::chaos::assertions::_re_export::AssertCmp::$cmp,
            __t,
            $crate::chaos::assertions::_re_export::AssertKind::NumericAlways,
            $maximize,
        );
        if !(__v $op __t) {
            $crate::chaos::assertions::record_always_violation(&__msg);
        }
    }};
    ($cmp:ident, $op:tt, $maximize:expr, $val:expr, $thresh:expr, $message:expr, { $($key:expr => $dval:expr),+ $(,)? }) => {{
        let __msg = $message;
        let __v = $crate::chaos::assertions::to_i128_saturating($val);
        let __t = $crate::chaos::assertions::to_i128_saturating($thresh);
        $crate::chaos::assertions::on_assertion_numeric(
            &__msg,
            __v,
            $crate::chaos::assertions::_re_export::AssertCmp::$cmp,
            __t,
            $crate::chaos::assertions::_re_export::AssertKind::NumericAlways,
            $maximize,
        );
        if !(__v $op __t) {
            $crate::chaos::assertions::record_always_violation(&__msg);
            eprintln!(
                concat!("[ASSERTION FAILED] {} ({}", stringify!($op), "{} failed, seed={}) | {}"),
                __msg, __v, __t,
                $crate::current_sim_seed(),
                $crate::chaos::assertions::format_details(
                    &[ $(($key, &$dval as &dyn std::fmt::Display)),+ ]
                )
            );
        }
    }};
}

/// Expansion of an `assert_sometimes_*` numeric comparison.
#[doc(hidden)]
#[macro_export]
macro_rules! __assert_sometimes_numeric {
    ($cmp:ident, $maximize:expr, $val:expr, $thresh:expr, $message:expr) => {{
        $crate::chaos::assertions::on_assertion_numeric(
            &$message,
            $crate::chaos::assertions::to_i128_saturating($val),
            $crate::chaos::assertions::_re_export::AssertCmp::$cmp,
            $crate::chaos::assertions::to_i128_saturating($thresh),
            $crate::chaos::assertions::_re_export::AssertKind::NumericSometimes,
            $maximize,
        );
    }};
}

/// Assert that `val <= threshold` always holds.
///
/// Does **not** panic on failure — records the violation and logs at ERROR level.
#[macro_export]
macro_rules! assert_always_less_than_or_equal_to {
    ($val:expr, $thresh:expr, $message:literal $(, { $($key:expr => $dval:expr),+ $(,)? })?) => {{
        $crate::__declare_site!(NumericAlways, true, true, $message);
        $crate::assert_always_less_than_or_equal_to!($val, $thresh, ($message) $(, { $($key => $dval),+ })?)
    }};
    ($val:expr, $thresh:expr, $message:expr $(, { $($key:expr => $dval:expr),+ $(,)? })?) => {{
        $crate::__assert_always_numeric!(
            Le, <=, true, $val, $thresh, $message $(, { $($key => $dval),+ })?
        );
    }};
}

/// Assert that `val > threshold` sometimes holds. Guides on watermark improvement.
#[macro_export]
macro_rules! assert_sometimes_greater_than {
    ($val:expr, $thresh:expr, $message:literal) => {{
        $crate::__declare_site!(NumericSometimes, true, true, $message);
        $crate::assert_sometimes_greater_than!($val, $thresh, ($message))
    }};
    ($val:expr, $thresh:expr, $message:expr) => {{
        $crate::__assert_sometimes_numeric!(Gt, true, $val, $thresh, $message);
    }};
}

/// Compound boolean assertion: all named bools should sometimes be true simultaneously.
///
/// Tracks a frontier (max number of simultaneously true bools). Forks when
/// the frontier advances.
///
/// # Usage
///
/// ```rust
/// use moonpool_sim::assert_sometimes_all;
///
/// let (node_a_healthy, node_b_healthy, node_c_healthy) = (true, true, false);
/// assert_sometimes_all!("all_nodes_healthy", [
///     ("node_a", node_a_healthy),
///     ("node_b", node_b_healthy),
///     ("node_c", node_c_healthy),
/// ]);
/// ```
#[macro_export]
macro_rules! assert_sometimes_all {
    ($msg:expr, [ $(($name:expr, $val:expr)),+ $(,)? ]) => {{
        $crate::chaos::assertions::on_assertion_sometimes_all($msg, &[ $(($name, $val)),+ ])
    }};
}

/// Per-value bucketed sometimes assertion with optional quality watermarks.
///
/// Each unique combination of identity keys gets its own bucket. On first
/// discovery of a new bucket creates a replay anchor for exploration. If
/// quality keys are provided, improvements create new anchors.
///
/// Up to four quality keys count, the first one the most significant. Each
/// quality value is in the range `0..=65535`
/// ([`moonpool_assertions::MAX_QUALITY`]): a larger value saturates to 65535
/// and a negative value counts as 0. Scale a value such as a byte count or a
/// time in milliseconds into the range, and keep "higher is better".
///
/// # Usage
///
/// ```rust
/// use moonpool_sim::assert_sometimes_each;
///
/// let (lock_id, depth, floor, hp) = (3_u32, 2_u32, 5_i64, 40_i64);
/// // Identity keys only
/// assert_sometimes_each!("gate", [("lock", lock_id), ("depth", depth)]);
///
/// // With quality watermarks
/// assert_sometimes_each!("descended", [("to_floor", floor)], [("health", hp)]);
/// ```
#[macro_export]
macro_rules! assert_sometimes_each {
    ($msg:expr, [ $(($name:expr, $val:expr)),+ $(,)? ]) => {{
        $crate::chaos::assertions::on_sometimes_each(
            $msg,
            &[ $(($name, $crate::chaos::assertions::to_i64_saturating($val))),+ ],
            &[],
        )
    }};
    ($msg:expr, [ $(($name:expr, $val:expr)),+ $(,)? ], [ $(($qname:expr, $qval:expr)),+ $(,)? ]) => {{
        $crate::chaos::assertions::on_sometimes_each(
            $msg,
            &[ $(($name, $crate::chaos::assertions::to_i64_saturating($val))),+ ],
            &[ $(($qname, $crate::chaos::assertions::to_i64_saturating($qval))),+ ],
        )
    }};
}

/// Re-exports for macro hygiene (`$crate::chaos::assertions::_re_export::*`).
pub mod _re_export {
    #[cfg(not(target_family = "wasm"))]
    pub use linkme;
    pub use moonpool_assertions::{AssertCmp, AssertKind};
}

// =============================================================================
// Link-time site registry (#383)
// =============================================================================

/// One assertion site, declared at link time by the macro that evaluates it.
///
/// Each `assert_always!`, `assert_sometimes!`, `assert_reachable!` and
/// numeric `assert_*` call with a **literal** message adds one entry to
/// [`declared_sites`]. A site whose message is computed at run time is not
/// declared. [`SimulationBuilder::require_declared_sites`](crate::SimulationBuilder::require_declared_sites)
/// makes the slots of the declared sites before the first seed, so a site
/// that no seed reaches is reported.
#[derive(Debug, Clone, Copy)]
pub struct DeclaredSite {
    /// The assertion kind of the site.
    pub kind: moonpool_assertions::AssertKind,
    /// The `must_hit` flag the site's evaluations pass.
    pub must_hit: bool,
    /// The watermark direction the site's evaluations pass.
    pub maximize: bool,
    /// The site's message: its identity.
    pub msg: &'static str,
    /// `module_path!()` of the call site.
    pub module: &'static str,
    /// `file!()` of the call site.
    pub file: &'static str,
    /// `line!()` of the call site.
    pub line: u32,
}

/// The distributed slice that the assertion macros add their sites to.
#[cfg(not(target_family = "wasm"))]
#[doc(hidden)]
#[linkme::distributed_slice]
pub static DECLARED_SITES: [DeclaredSite];

/// Every assertion site linked into this binary that has a literal message.
///
/// Empty on wasm, which has no link-time registry.
#[must_use]
pub fn declared_sites() -> &'static [DeclaredSite] {
    #[cfg(not(target_family = "wasm"))]
    {
        &DECLARED_SITES
    }
    #[cfg(target_family = "wasm")]
    {
        &[]
    }
}

/// Make the slots of the declared sites whose module path starts with one
/// of `module_prefixes`, except the sites whose message is in `exempt`.
/// Returns how many sites it declared.
pub(crate) fn declare_sites(module_prefixes: &[String], exempt: &[String]) -> usize {
    let mut declared = 0;
    for site in declared_sites() {
        let in_scope = module_prefixes
            .iter()
            .any(|prefix| site.module.starts_with(prefix.as_str()));
        if !in_scope || exempt.iter().any(|msg| msg == site.msg) {
            continue;
        }
        moonpool_assertions::declare_site(site.kind, site.must_hit, site.maximize, site.msg);
        declared += 1;
    }
    declared
}

/// Add one site to [`DECLARED_SITES`]. Used by the assertion macros; a
/// literal message is declared, any other message is not.
#[cfg(not(target_family = "wasm"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __declare_site {
    ($kind:ident, $must_hit:expr, $maximize:expr, $msg:literal) => {
        #[$crate::chaos::assertions::_re_export::linkme::distributed_slice(
            $crate::chaos::assertions::DECLARED_SITES
        )]
        #[linkme(crate = $crate::chaos::assertions::_re_export::linkme)]
        static __MOONPOOL_DECLARED_SITE: $crate::chaos::assertions::DeclaredSite =
            $crate::chaos::assertions::DeclaredSite {
                kind: $crate::chaos::assertions::_re_export::AssertKind::$kind,
                must_hit: $must_hit,
                maximize: $maximize,
                msg: $msg,
                module: module_path!(),
                file: file!(),
                line: line!(),
            };
    };
}

/// wasm has no link-time registry: declaring is a no-op.
#[cfg(target_family = "wasm")]
#[doc(hidden)]
#[macro_export]
macro_rules! __declare_site {
    ($($tokens:tt)*) => {};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_assertion_stats_new() {
        let stats = AssertionStats::new();
        assert_eq!(stats.total_checks, 0);
        assert_eq!(stats.successes, 0);
        assert!(stats.success_rate().abs() < f64::EPSILON);
    }

    #[test]
    fn test_assertion_stats_record() {
        let mut stats = AssertionStats::new();

        stats.record(true);
        assert_eq!(stats.total_checks, 1);
        assert_eq!(stats.successes, 1);
        assert!((stats.success_rate() - 100.0).abs() < f64::EPSILON);

        stats.record(false);
        assert_eq!(stats.total_checks, 2);
        assert_eq!(stats.successes, 1);
        assert!((stats.success_rate() - 50.0).abs() < f64::EPSILON);

        stats.record(true);
        assert_eq!(stats.total_checks, 3);
        assert_eq!(stats.successes, 2);
        let expected = 200.0 / 3.0;
        assert!((stats.success_rate() - expected).abs() < 1e-10);
    }

    #[test]
    fn test_assertion_stats_success_rate_edge_cases() {
        let mut stats = AssertionStats::new();
        assert!(stats.success_rate().abs() < f64::EPSILON);

        stats.record(false);
        assert!(stats.success_rate().abs() < f64::EPSILON);

        stats.record(true);
        assert!((stats.success_rate() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn sometimes_all_contract_requires_every_proposition() {
        moonpool_assertions::init();
        moonpool_assertions::reset();
        moonpool_assertions::assertion_sometimes_all(
            "compound contract",
            &[("a", true), ("b", false)],
        );

        let (_, coverage) = validate_assertion_contracts();
        assert_eq!(
            coverage,
            vec!["assert_sometimes_all!('compound contract') reached frontier 1/2"]
        );

        moonpool_assertions::assertion_sometimes_all(
            "compound contract",
            &[("a", true), ("b", true)],
        );
        let (_, coverage) = validate_assertion_contracts();
        assert!(
            coverage.is_empty(),
            "a compound contract whose parts all held has no coverage violation"
        );
        moonpool_assertions::clear();
    }

    #[test]
    fn slot_overflow_is_an_always_violation() {
        moonpool_assertions::init();
        moonpool_assertions::reset();

        for index in 0..=moonpool_assertions::MAX_ASSERTION_SLOTS {
            moonpool_assertions::assertion_bool(
                moonpool_assertions::AssertKind::Sometimes,
                true,
                true,
                &format!("overflow contract assertion {index}"),
            );
        }

        let (always, _) = validate_assertion_contracts();
        assert_eq!(
            always,
            vec![
                "assertion slot table dropped 1 evaluations (table full, or a slot never finished initializing)"
            ]
        );
        moonpool_assertions::clear();
    }

    #[test]
    fn bucket_overflow_is_an_always_violation() {
        moonpool_assertions::init();
        moonpool_assertions::reset();

        for index in 0..=moonpool_assertions::MAX_EACH_BUCKETS {
            let key = i64::try_from(index).expect("small index");
            moonpool_assertions::assertion_sometimes_each("overflow bucket", &[("key", key)], &[]);
        }

        let (always, _) = validate_assertion_contracts();
        assert_eq!(
            always,
            vec![
                "each-bucket table dropped 1 sometimes_each observations (table full, or a bucket never finished initializing)"
            ]
        );
        moonpool_assertions::clear();
    }

    /// An `assert_always!` and an `assert_sometimes!` sharing one message
    /// used to share one slot, so the always-failure below was evaluated
    /// under the sometimes contract and passed. It is now a violation (#260).
    #[test]
    fn a_message_shared_by_two_kinds_is_an_always_violation() {
        moonpool_assertions::init();
        moonpool_assertions::reset();

        crate::assert_sometimes!(true, "quorum lost");
        crate::assert_always!(false, "quorum lost");

        let (always, _) = validate_assertion_contracts();
        assert_eq!(
            always,
            vec![
                "assertion 'quorum lost' is shared by call sites of different kinds or by a colliding message"
            ]
        );
        moonpool_assertions::clear();
    }
    /// The first seed of a campaign resets the table when it makes its world.
    /// On several threads, another seed can have counted before that.
    #[test]
    fn a_shared_table_survives_the_reset_of_a_run() {
        moonpool_assertions::init();
        moonpool_assertions::reset();
        crate::assert_sometimes!(true, "counted by another thread");

        let shared = share_table();
        reset_assertion_results();
        assert_eq!(assertion_results().len(), 1);

        drop(shared);
        reset_assertion_results();
        assert!(assertion_results().is_empty());
        moonpool_assertions::clear();
    }
}
