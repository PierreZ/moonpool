//! The shape: [`Machine`], [`Step`], [`Durable`].

use std::fmt;

/// A role as a state machine without I/O.
///
/// A step is a function of the state and of one input. It returns what to
/// persist and what to send. The role does no I/O, reads no clock and draws no
/// random number: time is an input, and so is a random number.
///
/// ```rust
/// use moonpool_machine::{Durable, Machine, Step};
///
/// /// An acceptor of Paxos that knows Phase 1 only.
/// struct Acceptor {
///     promised: u64,
/// }
///
/// #[derive(Clone, Default)]
/// struct Disk {
///     promised: u64,
/// }
///
/// struct SetPromise(u64);
///
/// impl Durable for Disk {
///     type Write = SetPromise;
///     fn apply(&mut self, SetPromise(ballot): &SetPromise) {
///         self.promised = *ballot;
///     }
/// }
///
/// struct Prepare(u64);
///
/// #[derive(Debug, PartialEq)]
/// enum Answer {
///     Promise(u64),
///     Refused(u64),
/// }
///
/// impl Machine for Acceptor {
///     type Config = ();
///     type Input = Prepare;
///     type Output = Answer;
///     type Disk = Disk;
///
///     fn boot((): &(), disk: &Disk) -> Self {
///         Self { promised: disk.promised }
///     }
///
///     fn step(&mut self, Prepare(ballot): Prepare) -> Step<Self> {
///         if ballot <= self.promised {
///             return Step::new().send(Answer::Refused(self.promised));
///         }
///         self.promised = ballot;
///         Step::new().persist(SetPromise(ballot)).send(Answer::Promise(ballot))
///     }
/// }
///
/// // A unit test needs no driver: the disk is a value.
/// let mut disk = Disk::default();
/// let mut acceptor = Acceptor::boot(&(), &disk);
/// assert_eq!(acceptor.step(Prepare(7)).save(&mut disk), [Answer::Promise(7)]);
///
/// // A crash: drop the role, keep the disk.
/// let mut acceptor = Acceptor::boot(&(), &disk);
/// assert_eq!(acceptor.step(Prepare(3)).save(&mut disk), [Answer::Refused(7)]);
/// ```
pub trait Machine: Sized {
    /// What the role gets at each boot and never changes: its name, its
    /// peers, its limits. It is not on the disk.
    type Config;
    /// What makes the role take a step: a message, a request, a tick.
    type Input;
    /// What a step hands to the world: a message with its receiver, an answer
    /// to a client.
    type Output;
    /// What survives a crash.
    type Disk: Durable;

    /// Build the role from its disk: the first time, and after each crash.
    fn boot(config: &Self::Config, disk: &Self::Disk) -> Self;

    /// Take one step.
    ///
    /// The role may change its memory at once. If the writes of the step do not
    /// reach the disk, the driver drops the role, so nobody sees that memory.
    ///
    /// Use `assert!` on the state of the role only, never on what a peer
    /// sends: a fault of the network must not look like a bug.
    fn step(&mut self, input: Self::Input) -> Step<Self>;

    /// More work that is ready after a step, with no new input. The driver
    /// calls this until it returns `None`, and it persists and sends each
    /// answer before the next call.
    ///
    /// Most roles do not need it. It is for a core that gives its work in
    /// batches (`ready`, persist, send, `advance`): one batch is one [`Step`],
    /// so a crash can hit between two batches.
    fn more(&mut self) -> Option<Step<Self>> {
        None
    }
}

/// The type of the writes of a [`Machine`].
pub type WriteOf<M> = <<M as Machine>::Disk as Durable>::Write;

/// The durable state of a role, as a value.
///
/// It holds the contract with the store, in two rules:
///
/// - **The writes of one step are atomic.** A crash keeps all of them or none.
/// - **A step is on the disk before its messages leave.** The exception is a
///   [`relaxed`](Self::relaxed) write: it may wait for the next fsync. A crash
///   may lose the relaxed writes that no fsync covered, the last ones first.
///
/// A simulation uses the value as the disk. In production the store holds the
/// bytes, and builds this value once, to boot the role.
pub trait Durable: Clone {
    /// One change of the durable state.
    type Write;

    /// Change the state.
    fn apply(&mut self, write: &Self::Write);

    /// Whether `write` may wait for the next fsync. The protocol must stay
    /// safe when a crash loses it. No write is relaxed by default.
    #[must_use]
    fn relaxed(write: &Self::Write) -> bool {
        let _ = write;
        false
    }
}

/// A role with nothing on the disk: a crash loses all of its state.
impl Durable for () {
    type Write = std::convert::Infallible;
    fn apply(&mut self, write: &Self::Write) {
        match *write {}
    }
}

/// What one step wants from the world: writes, then outputs.
///
/// The outputs are private, so a driver cannot take them from the step by
/// mistake:
///
/// ```compile_fail,E0616
/// use moonpool_machine::{Machine, Step};
/// fn drive<M: Machine>(role: &mut M, input: M::Input, send: impl Fn(M::Output)) {
///     let step = role.step(input);
///     for output in step.outputs { // error: the field `outputs` is private
///         send(output);
///     }
/// }
/// ```
///
/// [`persisted`](Self::persisted) gives them, and its name is the promise that
/// the caller makes. The compiler does not check that promise. A
/// [`Driver`](crate::Driver) keeps it for you.
#[must_use = "a step that is dropped loses its writes and its messages"]
pub struct Step<M: Machine> {
    pub(crate) writes: Vec<WriteOf<M>>,
    pub(crate) outputs: Vec<M::Output>,
}

impl<M: Machine> Step<M> {
    /// A step that asks for nothing.
    pub fn new() -> Self {
        Self {
            writes: Vec::new(),
            outputs: Vec::new(),
        }
    }

    /// Add a write.
    pub fn persist(mut self, write: WriteOf<M>) -> Self {
        self.writes.push(write);
        self
    }

    /// Add several writes, in order.
    pub fn persist_all(mut self, writes: impl IntoIterator<Item = WriteOf<M>>) -> Self {
        self.writes.extend(writes);
        self
    }

    /// Add an output, to send once every write of the step is durable.
    pub fn send(mut self, output: M::Output) -> Self {
        self.outputs.push(output);
        self
    }

    /// Add several outputs.
    pub fn send_all(mut self, outputs: impl IntoIterator<Item = M::Output>) -> Self {
        self.outputs.extend(outputs);
        self
    }

    /// The writes, to persist in order and all together.
    #[must_use]
    pub fn writes(&self) -> &[WriteOf<M>] {
        &self.writes
    }

    /// The writes are durable: take the outputs, to send them.
    #[must_use]
    pub fn persisted(self) -> Vec<M::Output> {
        self.outputs
    }

    /// Save the writes on a disk that is a value, and take the outputs: a
    /// whole step of a unit test.
    #[must_use]
    pub fn save(self, disk: &mut M::Disk) -> Vec<M::Output> {
        for write in &self.writes {
            disk.apply(write);
        }
        self.persisted()
    }
}

impl<M: Machine> Default for Step<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M: Machine> fmt::Debug for Step<M>
where
    WriteOf<M>: fmt::Debug,
    M::Output: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step")
            .field("writes", &self.writes)
            .field("outputs", &self.outputs)
            .finish()
    }
}
