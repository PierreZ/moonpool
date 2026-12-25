//! The loop that runs a role: [`Driver`] and its [`Host`].

use std::fmt;
use std::future::Future;

use crate::{Done, Machine, WriteOf};

/// What a role needs from the program around it.
///
/// Production writes one over its store and its network. `moonpool-walk` has
/// one over a disk that is a value, and it crashes the role in each method.
pub trait Host<M: Machine> {
    /// Why the store or the network cannot go on. It stops the role.
    type Error;

    /// Make `writes` durable, all of them or none, in order. Return once they
    /// are. A batch of [`relaxed`](crate::Durable::relaxed) writes alone needs
    /// no fsync. `writes` may be empty.
    ///
    /// The future has no `Send` bound, so that a runtime with one thread for
    /// each core can implement it. The compiler sees whether the future of
    /// your own host is `Send`.
    fn persist(&mut self, writes: &[WriteOf<M>]) -> impl Future<Output = Result<(), Self::Error>>;

    /// The writes are persisted and nothing is sent yet: a place to look at the
    /// step, for a trace or for a model. A crash may still lose a batch of
    /// relaxed writes. Does nothing by default.
    fn done(&mut self, role: &M, done: &Done<'_, M>) {
        let _ = (role, done);
    }

    /// Hand the outputs to the network, in order. The network may lose them:
    /// that is no error.
    ///
    /// # Errors
    ///
    /// When the role must stop.
    fn send(&mut self, outputs: Vec<M::Output>) -> Result<(), Self::Error>;
}

/// Runs a role: persist, then send, for each step.
///
/// Production and simulation use the same loop, so the order that the
/// simulation judges is the order that production has.
///
/// ```rust
/// use moonpool_machine::{Driver, Host, Machine, Step};
/// # use std::convert::Infallible;
/// # struct Echo;
/// # impl Machine for Echo {
/// #     type Config = ();
/// #     type Input = u64;
/// #     type Output = u64;
/// #     type Disk = ();
/// #     fn boot((): &(), (): &()) -> Self { Echo }
/// #     fn step(&mut self, n: u64) -> Step<Self> { Step::new().send(n) }
/// # }
/// struct Node { sent: Vec<u64> /* and the file of the journal */ }
///
/// impl Host<Echo> for Node {
///     type Error = std::io::Error;
///     async fn persist(&mut self, writes: &[Infallible]) -> std::io::Result<()> {
///         // self.journal.append(writes).await?; self.journal.sync().await
///         Ok(())
///     }
///     fn send(&mut self, outputs: Vec<u64>) -> std::io::Result<()> {
///         self.sent.extend(outputs);
///         Ok(())
///     }
/// }
///
/// async fn run(node: &mut Node) -> Result<(), moonpool_machine::Stopped<std::io::Error>> {
///     let mut driver = Driver::<Echo>::boot(&(), &());
///     driver.step(7, node).await
/// }
/// ```
///
/// A step that does not end stops the driver for good: the host gave an error,
/// or the future of the step was dropped. The memory of the role is then ahead
/// of its disk, so the only way on is a new [`boot`](Self::boot) from the disk.
pub struct Driver<M> {
    role: Option<M>,
}

impl<M: Machine> Driver<M> {
    /// Boot the role from its disk.
    pub fn boot(config: &M::Config, disk: &M::Disk) -> Self {
        Self {
            role: Some(M::boot(config, disk)),
        }
    }

    /// The role, or `None` once the driver stopped.
    #[must_use]
    pub fn role(&self) -> Option<&M> {
        self.role.as_ref()
    }

    /// Give the role one input, and do all the work that follows.
    ///
    /// # Errors
    ///
    /// The error of the host, or [`Stopped::Before`] when an earlier step did
    /// not end.
    pub async fn step<H: Host<M>>(
        &mut self,
        input: M::Input,
        host: &mut H,
    ) -> Result<(), Stopped<H::Error>> {
        // The role comes back only when the step ends.
        let mut role = self.role.take().ok_or(Stopped::Before)?;
        let mut next = Some(role.step(input));
        while let Some(step) = next {
            host.persist(&step.writes).await.map_err(Stopped::Host)?;
            let done = Done {
                input: None,
                writes: &step.writes,
                outputs: &step.outputs,
            };
            host.done(&role, &done);
            host.send(step.outputs).map_err(Stopped::Host)?;
            next = role.more();
        }
        self.role = Some(role);
        Ok(())
    }
}

/// Why a [`Driver`] did not end a step. Boot the role again from its disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped<E> {
    /// The host failed in this step.
    Host(E),
    /// An earlier step did not end.
    Before,
}

impl<E: fmt::Display> fmt::Display for Stopped<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(error) => write!(f, "the role stopped: {error}"),
            Self::Before => f.write_str("the role stopped in an earlier step"),
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for Stopped<E> {}
