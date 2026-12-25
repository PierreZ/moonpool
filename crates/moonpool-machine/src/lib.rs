//! The shape of a state machine without I/O that moonpool can verify.
//!
//! Deterministic simulation asks one thing of an architecture: the code
//! reaches the world through providers, so one seed owns the world. This crate
//! asks for a second thing, one level lower: **a role is a function of its
//! state and of one input, it returns writes and messages, and it shows its
//! state.** A role with this shape gets three checks from one description:
//!
//! - a walk (`moonpool-walk`) runs the real code on random schedules, with a
//!   crash at each point between a write and a message;
//! - a model (`moonpool-quint`) follows each step of each walk;
//! - a model checker explores the model, and the walk runs its counterexample
//!   on the code.
//!
//! ## The parts
//!
//! | Part | Role |
//! |------|------|
//! | [`Machine`], [`Step`] | the role: `boot` from the disk, one `step` for each input |
//! | [`Durable`] | what is on the disk, and what a crash may lose |
//! | [`Driver`], [`Host`] | the loop that persists before it sends, for production and for simulation |
//! | [`Networked`] | which inputs are messages, and who gets which output |
//! | [`Modeled`], [`Done`] | the link to a model: the label of a step, the view of the state |
//! | [`Follow`] | what a model answers |
//! | [`Label`], [`View`], [`Value`] | steps and states in the words of a model |
//!
//! The crate has no dependency, and it builds for `wasm32-unknown-unknown`: a
//! production role depends on it.
//!
//! The guide is the chapter
//! [Write a Role as a State Machine](https://pierrez.github.io/moonpool/part5-building-on-top/10-machines.html).

#![deny(missing_docs)]

mod driver;
mod machine;
mod model;
mod network;
mod value;

pub use driver::{Driver, Host, Stopped};
pub use machine::{Durable, Machine, Step, WriteOf};
pub use model::{Done, Follow, Modeled, State};
pub use network::{Networked, NodeId};
pub use value::{Label, Place, Value, View};
