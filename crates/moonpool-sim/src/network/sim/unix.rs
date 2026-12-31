//! Unix stream sockets, and the bytes between them.
//!
//! ```text
//! application write
//!     |  cut into pieces, refused while the send buffer is full
//! on its way              Endpoint::inbox, past `landed`
//!     |  UnixDelivery event, after a write latency
//! receive queue           Endpoint::inbox, up to `landed`
//!     |  a read takes what landed, and gives the writer its room back
//! application read
//! ```
//!
//! Both ends are on one host, so no fault of a link is between them: nothing
//! cuts them, holds them or flips a bit. A program still meets the full queue
//! of a listener, a full buffer, and a peer that died. The numbers and the
//! errors are those of Linux.
//!
//! The file of a listening socket is on the disk of its process, where the
//! storage engine has it ([`bind_socket`]). It outlives the listener. A connect
//! finds the file there first, and then asks here who listens behind it.
//!
//! [`bind_socket`]: crate::storage::sim::StorageEngine::bind_socket

use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Read},
    net::IpAddr,
    task::{Poll, Waker},
    time::Duration,
};

use crate::{
    assert_reachable,
    network::config::sample_latency,
    sim::wakers::{WakeBatch, WakerRegistry},
    storage::sim::FileId,
};

use super::{
    NetworkEvent, UnixStreamId,
    engine::{NetworkActions, NetworkSimulation},
};

/// The send buffer of a socket: `net.core.wmem_default` of Linux.
const SEND_BUFFER_BYTES: usize = 212_992;

/// The longest piece that a write is cut into.
const MAX_PIECE_BYTES: usize = 36_544;

/// What a piece of `len` bytes takes of the send buffer. Linux counts the memory
/// that holds it: a header, one block whose size is a power of two, and whole
/// pages for what the block does not hold.
fn room_of(len: usize) -> usize {
    let in_pages = len.saturating_sub(3_776).next_multiple_of(4_096);
    let in_block = len.saturating_sub(in_pages);
    256 + (320 + in_block).next_power_of_two().max(512) + in_pages
}

/// Bytes of one write.
#[derive(Debug)]
struct Piece {
    /// What no read has taken yet.
    bytes: VecDeque<u8>,
    /// What it takes of the send buffer, until a read takes its last byte.
    room: usize,
}

/// What a read finds behind the bytes of an inbox.
#[derive(Debug, Clone, Copy)]
enum Behind {
    /// Nothing yet: more bytes can come.
    Open,
    /// The end of the stream: the peer closed, or shut its writes down.
    End,
    /// A reset, which one read reports, and then the end: the peer closed on
    /// bytes that it did not read, or nobody accepted the connection.
    Reset,
}

/// One end of a connection.
#[derive(Debug)]
struct Endpoint {
    /// The process that holds it, or whose listener has it in its queue.
    owner: IpAddr,
    /// The other end, until it closes.
    peer: Option<UnixStreamId>,
    /// What the peer wrote and no read took, oldest first.
    inbox: VecDeque<Piece>,
    /// How many pieces of `inbox` landed. The others are on their way.
    landed: usize,
    /// What is behind `inbox`.
    behind: Behind,
    /// This end shut its writes down.
    shut_down: bool,
    /// What the pieces of this end take of its send buffer.
    used: usize,
    /// A write found no room for all its bytes. The next one waits until the
    /// buffer is a quarter full, as a program that waits for the socket to be
    /// writable does.
    full: bool,
}

impl Endpoint {
    fn new(owner: IpAddr, peer: UnixStreamId) -> Self {
        Self {
            owner,
            peer: Some(peer),
            inbox: VecDeque::new(),
            landed: 0,
            behind: Behind::Open,
            shut_down: false,
            used: 0,
            full: false,
        }
    }

    /// Move what landed into `buf`. Returns how many bytes that is, and the
    /// room in the buffer of the peer that is free again.
    fn take_landed(&mut self, buf: &mut [u8]) -> io::Result<(usize, usize)> {
        let (mut taken, mut room) = (0, 0);
        while self.landed > 0
            && taken < buf.len()
            && let Some(piece) = self.inbox.front_mut()
        {
            taken += piece.bytes.read(&mut buf[taken..])?;
            if piece.bytes.is_empty() {
                room += piece.room;
                self.landed -= 1;
                self.inbox.pop_front();
            }
        }
        Ok((taken, room))
    }

    /// Whether the room a read gave back lets the writer go on.
    fn give_back(&mut self, room: usize) -> bool {
        self.used -= room;
        let opens = self.full && self.used <= SEND_BUFFER_BYTES / 4;
        self.full &= !opens;
        opens
    }
}

/// A listening socket.
#[derive(Debug)]
struct Listener {
    owner: IpAddr,
    /// The ends that no accept took, oldest first.
    queue: VecDeque<UnixStreamId>,
    /// How many of them an accept can take: their latency is over.
    ready: usize,
    /// The accepts that wait, each under the number of its call.
    accepts: WakerRegistry<u64>,
}

/// Every Unix socket of the world.
#[derive(Debug, Default)]
pub(super) struct UnixNetwork {
    /// The live listeners, each under the file of its socket.
    listeners: BTreeMap<FileId, Listener>,
    ends: BTreeMap<UnixStreamId, Endpoint>,
    next_stream_id: u64,
    readers: WakerRegistry<UnixStreamId>,
    writers: WakerRegistry<UnixStreamId>,
}

impl UnixNetwork {
    /// Connect an end of `left` to an end of `right`.
    fn pair(&mut self, left: IpAddr, right: IpAddr) -> (UnixStreamId, UnixStreamId) {
        let ids = (
            UnixStreamId(self.next_stream_id),
            UnixStreamId(self.next_stream_id + 1),
        );
        self.next_stream_id += 2;
        self.ends.insert(ids.0, Endpoint::new(left, ids.1));
        self.ends.insert(ids.1, Endpoint::new(right, ids.0));
        ids
    }

    fn end_mut(&mut self, id: UnixStreamId) -> io::Result<&mut Endpoint> {
        self.ends.get_mut(&id).ok_or_else(closed_socket_error)
    }

    /// Nothing more comes to `id`. A read learns it now, or after the bytes
    /// that are on their way: each of them wakes it when it lands.
    fn end_inbox(&mut self, id: UnixStreamId, behind: Behind, wakes: &mut WakeBatch) {
        if let Some(end) = self.ends.get_mut(&id) {
            end.behind = behind;
            if end.inbox.is_empty() {
                wakes.push(self.readers.take(&id));
            }
        }
    }
}

fn closed_socket_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the socket is closed: its process died, or the simulation is over",
    )
}

impl NetworkSimulation {
    /// Listen behind the file `socket`, for the process at `owner`.
    pub(crate) fn listen_unix(&mut self, socket: FileId, owner: IpAddr) {
        self.unix.listeners.insert(
            socket,
            Listener {
                owner,
                queue: VecDeque::new(),
                ready: 0,
                accepts: WakerRegistry::default(),
            },
        );
    }

    /// Connect a process at `owner` to whoever listens behind `file`.
    pub(crate) fn connect_unix(
        &mut self,
        file: Option<FileId>,
        owner: IpAddr,
        now: Duration,
    ) -> io::Result<(UnixStreamId, NetworkActions)> {
        let listening = file.and_then(|socket| Some((socket, self.unix.listeners.get(&socket)?)));
        let Some((socket, listener)) = listening else {
            assert_reachable!("network: a Unix connect finds a file with nobody behind it");
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "connection refused: nobody listens behind the file",
            ));
        };
        if listener.queue.len() >= self.state.config.accept_backlog_capacity {
            assert_reachable!("network: a Unix connect finds the queue of the listener full");
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the queue of the listener is full",
            ));
        }
        let (client, server) = self.unix.pair(owner, listener.owner);
        if let Some(listener) = self.unix.listeners.get_mut(&socket) {
            listener.queue.push_back(server);
        }
        let mut actions = NetworkActions::default();
        let latency = sample_latency(&self.state.config.accept_latency);
        actions.schedule_at(now + latency, NetworkEvent::UnixConnection { socket });
        Ok((client, actions))
    }

    /// Two ends of one connection, both of the process at `owner`.
    pub(crate) fn pair_unix(&mut self, owner: IpAddr) -> (UnixStreamId, UnixStreamId) {
        self.unix.pair(owner, owner)
    }

    /// One more connection of the listener behind `socket` can be accepted.
    pub(super) fn handle_unix_connection(&mut self, socket: FileId, wakes: &mut WakeBatch) {
        if let Some(listener) = self.unix.listeners.get_mut(&socket) {
            listener.ready += 1;
            wakes.extend(listener.accepts.drain().map(|(_, waker)| waker));
        }
    }

    /// Take the oldest connection of the listener behind `socket`, for the
    /// accept with the number `call`.
    pub(crate) fn poll_accept_unix(
        &mut self,
        socket: FileId,
        call: u64,
        waker: &Waker,
    ) -> Poll<io::Result<UnixStreamId>> {
        let Some(listener) = self.unix.listeners.get_mut(&socket) else {
            return Poll::Ready(Err(closed_socket_error()));
        };
        if listener.ready > 0
            && let Some(id) = listener.queue.pop_front()
        {
            listener.ready -= 1;
            return Poll::Ready(Ok(id));
        }
        listener.accepts.register(call, waker);
        Poll::Pending
    }

    /// The accept with the number `call` ended or was dropped.
    pub(crate) fn forget_unix_accept(&mut self, socket: FileId, call: u64) {
        if let Some(listener) = self.unix.listeners.get_mut(&socket) {
            listener.accepts.take(&call);
        }
    }

    /// Read what landed at `id`.
    pub(crate) fn poll_read_unix(
        &mut self,
        id: UnixStreamId,
        buf: &mut [u8],
        context_waker: &Waker,
        wakes: &mut WakeBatch,
    ) -> Poll<io::Result<usize>> {
        let end = self.unix.end_mut(id)?;
        if end.landed > 0 {
            let (taken, room) = end.take_landed(buf)?;
            if let Some(peer) = end.peer
                && self.unix.end_mut(peer)?.give_back(room)
            {
                wakes.push(self.unix.writers.take(&peer));
            }
            return Poll::Ready(Ok(taken));
        }
        if end.inbox.is_empty() {
            match end.behind {
                Behind::Open => {}
                Behind::End => return Poll::Ready(Ok(0)),
                Behind::Reset => {
                    end.behind = Behind::End;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "connection reset: the peer closed and did not read all it was sent",
                    )));
                }
            }
        }
        self.unix.readers.register(id, context_waker);
        Poll::Pending
    }

    /// Write `bytes` to the peer of `id`, or the first of them when they do not
    /// all find room.
    pub(crate) fn poll_write_unix(
        &mut self,
        id: UnixStreamId,
        bytes: &[u8],
        now: Duration,
        waker: &Waker,
        actions: &mut NetworkActions,
    ) -> Poll<io::Result<usize>> {
        let end = self.unix.end_mut(id)?;
        let Some(peer) = end.peer.filter(|_| !end.shut_down) else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "broken pipe: the peer closed, or this end shut its writes down",
            )));
        };
        let mut sent = 0;
        let mut pieces = Vec::new();
        for piece in bytes.chunks(MAX_PIECE_BYTES) {
            if end.full || end.used >= SEND_BUFFER_BYTES {
                assert_reachable!("network: a Unix write finds the send buffer full");
                end.full = true;
                break;
            }
            let room = room_of(piece.len());
            end.used += room;
            sent += piece.len();
            pieces.push(Piece {
                bytes: VecDeque::from(piece.to_vec()),
                room,
            });
        }
        if end.full && sent == 0 {
            self.unix.writers.register(id, waker);
            return Poll::Pending;
        }
        for piece in pieces {
            // Each one brings the oldest that is on its way: none passes
            // another.
            let latency = sample_latency(&self.state.config.write_latency);
            actions.schedule_at(
                now + latency,
                NetworkEvent::UnixDelivery { stream_id: peer },
            );
            self.unix.end_mut(peer)?.inbox.push_back(piece);
        }
        Poll::Ready(Ok(sent))
    }

    /// Whether a read at `id` has something to say: what `poll_read_unix`
    /// answers at once.
    pub(crate) fn poll_unix_read_ready(&mut self, id: UnixStreamId, waker: &Waker) -> Poll<()> {
        let waits = self.unix.ends.get(&id).is_some_and(|end| {
            let ended = end.inbox.is_empty() && !matches!(end.behind, Behind::Open);
            end.landed == 0 && !ended
        });
        if !waits {
            return Poll::Ready(());
        }
        self.unix.readers.register(id, waker);
        Poll::Pending
    }

    /// Whether a write at `id` is worth a try. It is not after one that found
    /// too little room, until the buffer is a quarter full.
    pub(crate) fn poll_unix_write_ready(&mut self, id: UnixStreamId, waker: &Waker) -> Poll<()> {
        let waits = self
            .unix
            .ends
            .get(&id)
            .is_some_and(|end| end.full && end.peer.is_some() && !end.shut_down);
        if !waits {
            return Poll::Ready(());
        }
        self.unix.writers.register(id, waker);
        Poll::Pending
    }

    /// The oldest piece on its way to `id` lands.
    pub(super) fn handle_unix_delivery(&mut self, id: UnixStreamId, wakes: &mut WakeBatch) {
        // It has nowhere to land once `id` is closed.
        if let Some(end) = self.unix.ends.get_mut(&id) {
            end.landed += 1;
            wakes.push(self.unix.readers.take(&id));
        }
    }

    /// `shutdown(SHUT_WR)`: the peer reads what is on its way, then the end. A
    /// writer that waits for room learns that it has nothing to wait for.
    pub(crate) fn shut_down_unix(&mut self, id: UnixStreamId) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        if let Some(end) = self.unix.ends.get_mut(&id) {
            end.shut_down = true;
            wakes.push(self.unix.writers.take(&id));
            if let Some(peer) = end.peer {
                self.unix.end_inbox(peer, Behind::End, &mut wakes);
            }
        }
        wakes
    }

    /// Close the end `id`. What it wrote still lands at the peer.
    pub(crate) fn close_unix_stream(&mut self, id: UnixStreamId) -> WakeBatch {
        self.close_unix_end(id, false)
    }

    /// Close the end `id`. The peer is told of the bytes it wrote that nobody
    /// will read, or of a connection that nobody accepted.
    fn close_unix_end(&mut self, id: UnixStreamId, never_accepted: bool) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        let Some(end) = self.unix.ends.remove(&id) else {
            return wakes;
        };
        wakes.push(self.unix.readers.take(&id));
        wakes.push(self.unix.writers.take(&id));
        if let Some(peer) = end.peer
            && let Some(peer_end) = self.unix.ends.get_mut(&peer)
        {
            peer_end.peer = None;
            let behind = if never_accepted || !end.inbox.is_empty() {
                assert_reachable!("network: a Unix close resets its peer");
                Behind::Reset
            } else {
                Behind::End
            };
            wakes.push(self.unix.writers.take(&peer));
            self.unix.end_inbox(peer, behind, &mut wakes);
        }
        wakes
    }

    /// Stop listening behind `socket`: the connections that nobody accepted are
    /// reset. The file stays.
    pub(crate) fn close_unix_listener(&mut self, socket: FileId) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        if let Some(mut listener) = self.unix.listeners.remove(&socket) {
            wakes.extend(listener.accepts.drain().map(|(_, waker)| waker));
            for id in listener.queue {
                wakes.append(self.close_unix_end(id, true));
            }
        }
        wakes
    }

    /// The process on `ip` died: its listeners and its streams close.
    pub(crate) fn close_unix_for_ip(&mut self, ip: IpAddr) -> WakeBatch {
        self.close_unix_where(|owner| owner == ip)
    }

    /// The world is over: every socket closes.
    pub(super) fn close_all_unix(&mut self) -> WakeBatch {
        self.close_unix_where(|_| true)
    }

    fn close_unix_where(&mut self, closes: impl Fn(IpAddr) -> bool) -> WakeBatch {
        let mut wakes = WakeBatch::default();
        let sockets: Vec<FileId> = (self.unix.listeners.iter())
            .filter(|(_, listener)| closes(listener.owner))
            .map(|(socket, _)| *socket)
            .collect();
        for socket in sockets {
            wakes.append(self.close_unix_listener(socket));
        }
        let ends: Vec<UnixStreamId> = (self.unix.ends.iter())
            .filter(|(_, end)| closes(end.owner))
            .map(|(id, _)| *id)
            .collect();
        for id in ends {
            wakes.append(self.close_unix_stream(id));
        }
        wakes
    }
}
