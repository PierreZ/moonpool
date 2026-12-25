//! The simulated network engine and its provider types.
//!
//! [`SimNetworkProvider`] implements [`NetworkProvider`](crate::NetworkProvider)
//! and hands out [`SimTcpListener`](crate::network::sim::SimTcpListener)s and
//! [`SimTcpStream`](crate::network::sim::SimTcpStream)s. It also implements
//! [`DatagramProvider`](crate::DatagramProvider), for
//! [`SimUdpSocket`](crate::network::sim::SimUdpSocket)s, and
//! [`UnixSocketProvider`](crate::UnixSocketProvider), for
//! [`SimUnixListener`](crate::network::sim::SimUnixListener)s and
//! [`SimUnixStream`](crate::network::sim::SimUnixStream)s. The engine that
//! owns listeners, connections, UDP sockets, topology, faults and wakers is internal: it
//! receives targeted [`NetworkEvent`](crate::NetworkEvent)s from the [`SimWorld`](crate::SimWorld)
//! scheduler and returns its wakes to the coordinator, which runs them after
//! it releases the world lock.

mod datagram;
mod delay;
mod delivery;
mod engine;
mod event;
mod facade;
mod faults;
mod provider;
mod state;
mod stream;
mod types;
mod udp;
mod unix;
mod unix_socket;

pub(crate) use datagram::UdpWaiter;
pub(crate) use delay::NetworkDelay;
pub(crate) use engine::{
    AcceptWaiterId, ConnectWaiterId, NetworkActions, NetworkSimulation, PendingPublish,
};
pub use event::{NetworkEvent, NetworkOperationId};
pub use provider::SimNetworkProvider;
pub use state::{CloseReason, DeathNotice};
pub use stream::{SimTcpListener, SimTcpStream};
pub(crate) use types::UdpSocketId;
pub use types::{ConnectionId, DatagramId, ListenerId, UnixStreamId};
pub use udp::SimUdpSocket;
pub use unix_socket::{SimUnixListener, SimUnixStream};
