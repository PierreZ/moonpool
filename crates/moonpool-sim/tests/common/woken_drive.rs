//! Drive a simulation-backed future by hand, as an executor does: poll it again
//! only after a wake. A lost wake then fails the test.
//!
//! Shared by the test binaries that include it with `#[path]`, next to
//! `wakes.rs`.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll};

use moonpool_sim::SimWorld;

use crate::wakes::counting_waker;

/// Run `future` to completion.
pub fn drive<F: Future>(sim: &mut SimWorld, future: F) -> F::Output {
    let (wake_count, waker) = counting_waker();
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        let answered = wake_count.get();
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        while wake_count.get() == answered {
            assert!(sim.has_pending_events(), "nothing is left to wake the task");
            sim.step();
        }
    }
}
