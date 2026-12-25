//! The link between a role and the messages of its system: [`Networked`].

use crate::Machine;

/// The name of a node of a system.
pub type NodeId = u64;

/// How a role sits on the network of a system: from a message to its input,
/// and from its output to messages.
///
/// The roles of one system share one message type. The kit routes the
/// messages with it, and so can the loop of production.
pub trait Networked: Machine {
    /// The message type that all the roles of the system share.
    type Message;

    /// The input that `message` is for this role. `None` drops a message that
    /// is not for it.
    fn receive(message: Self::Message) -> Option<Self::Input>;

    /// The messages of `output`, each with its receiver. An output that is no
    /// message (an answer to the caller) gives none.
    fn send(output: Self::Output) -> Vec<(NodeId, Self::Message)>;
}
