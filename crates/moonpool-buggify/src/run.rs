//! Run-scoped state: values the code under test keeps for the simulator,
//! that live for one simulation run.
//!
//! Code that calls [`shard!`](crate::shard!) sometimes needs a memory of
//! its own across calls: the highest leader seen, the configurations still
//! in force, the last set it declared. A `thread_local!` of the code would
//! outlive the run, and the next run on the thread would read it: the seed
//! would no longer replay alone. [`with`] keeps such a value in a store
//! that [`buggify_init`](crate::buggify_init) and
//! [`buggify_reset`](crate::buggify_reset) empty, so every run starts from
//! the value's `Default`.
//!
//! ```
//! use std::collections::BTreeSet;
//!
//! #[derive(Default)]
//! struct Seen(BTreeSet<u64>);
//!
//! // Outside a simulation the store is inert: `f` does not run.
//! assert_eq!(moonpool_buggify::run::with(|seen: &mut Seen| seen.0.insert(1)), None);
//! ```
//!
//! The store holds one value per type: give each memory a type of its own.
//! Like the other marks, it is inert outside a simulation
//! ([`is_simulated`](crate::is_simulated) is false): [`with`] returns `None`
//! and keeps nothing, so production code pays nothing for it.

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::BTreeMap;

thread_local! {
    static STORE: RefCell<BTreeMap<TypeId, Box<dyn Any>>> = RefCell::new(BTreeMap::new());
}

/// Run `f` on this run's value of type `T`, created from `T::default()` at
/// its first use in the run. Returns `None`, without running `f`, outside a
/// simulation.
///
/// `f` may call [`with`] for another type. A nested call for the same type
/// sees a fresh `T::default()`, and the outer call's value replaces it when
/// the outer call ends: do not nest calls for one type.
pub fn with<T: Default + 'static, R>(f: impl FnOnce(&mut T) -> R) -> Option<R> {
    if !crate::is_simulated() {
        return None;
    }
    let key = TypeId::of::<T>();
    let taken = STORE.with(|store| store.borrow_mut().remove(&key));
    let mut value = taken
        .and_then(|value| value.downcast::<T>().ok())
        .unwrap_or_default();
    let out = f(&mut value);
    STORE.with(|store| store.borrow_mut().insert(key, value));
    Some(out)
}

/// Empty the store: each value starts again from its `Default`.
/// [`buggify_init`](crate::buggify_init) and
/// [`buggify_reset`](crate::buggify_reset) call it.
pub fn clear() {
    STORE.with(|store| store.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Count(u32);

    #[derive(Default)]
    struct Other(u32);

    fn half() -> f64 {
        0.5
    }

    #[test]
    fn a_value_lives_for_one_run() {
        crate::buggify_reset();
        crate::clear_random_source();
        assert_eq!(with(|c: &mut Count| c.0 += 1), None, "inert outside a run");

        crate::set_random_source(half);
        crate::buggify_init(0.5);
        with(|c: &mut Count| c.0 += 1);
        assert_eq!(with(|c: &mut Count| c.0), Some(1));
        assert_eq!(
            with(|o: &mut Other| {
                o.0 = 9;
                with(|c: &mut Count| c.0)
            }),
            Some(Some(1)),
            "a call nests a call for another type"
        );
        assert_eq!(with(|o: &mut Other| o.0), Some(9));

        crate::buggify_init(0.5);
        assert_eq!(
            with(|c: &mut Count| c.0),
            Some(0),
            "the next run starts fresh"
        );
        crate::buggify_reset();
        crate::clear_random_source();
    }
}
