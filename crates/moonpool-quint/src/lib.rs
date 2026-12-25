//! A [Quint](https://quint-lang.org) model that follows a test in the same
//! process.
//!
//! A test drives the real code: a random walk of `moonpool-walk`, a
//! simulation, a script. A Quint model states the rules of the protocol in
//! a page. After each step of the code, the model takes the same step, and
//! the state of the code must equal the state of the model. So one short
//! file judges every step of every seed, and a wrong step is red where it
//! happens, not where its damage shows.
//!
//! ## The parts
//!
//! | Part | Role |
//! |------|------|
//! | [`Follower`] | the model: [`start`](Follower::start), [`follow`](Follower::follow), [`compare`](Follower::compare), [`holds`](Follower::holds) |
//! | [`Label`], [`label!`] | a step of the code: an action of the model and every argument |
//! | [`View`], [`view!`] | the part of the state of the code that the model has too |
//! | [`Value`], [`record!`] | a Quint value |
//! | [`Refusal`] | why the model did not follow, with both states |
//! | [`ItfTrace`] | a trace that Quint or a model checker wrote |
//!
//! ## What the model needs
//!
//! - Each action that the code takes has every choice as a parameter:
//!   `action Promise(a: str, b: int): bool = all { .. }`. The model has no
//!   random choice then, and one step costs about as much as the action. An
//!   action with a `nondet` or an `any` is refused.
//! - An action gives a value to every variable, and it is one step: `then`,
//!   `reps`, `expect` and `fail` are for the `run` tests of Quint.
//! - The model is one module with no `import` and no instance.
//! - A step that the model allows and the code did not take is no fault. A
//!   step of the code that the model does not have is either a bug of the
//!   code or a missing action of the model. Fix one of them: there is no
//!   list of steps to skip.
//!
//! The same file goes to the simulator of Quint and to its model checkers:
//! `step` then picks the arguments with `nondet`.
//!
//! ## Limits
//!
//! The follower judges safety, step by step. It says nothing on liveness.
//! It is as blind as the view: a variable that no view shows is judged only
//! by the later steps that depend on it
//! ([`never_compared`](Follower::never_compared) lists them). And a rule
//! that the model does not state is not judged, so prove for each rule that
//! a planted bug turns the follower red.

#![deny(missing_docs)]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod compile;
mod engine;
mod follower;
mod itf;
mod types;

pub use compile::LoadError;
pub use follower::{Follower, Refusal};
pub use itf::{ItfState, ItfTrace};
pub use moonpool_machine::{Label, Place, Value, View, label, record, view};
