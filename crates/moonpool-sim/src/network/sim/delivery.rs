//! Data delivery: the send paths, in-flight hold and release, landing, corruption and clogging.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    task::Waker,
    time::Duration,
};

use crate::{
    chaos::fault_events::SimFaultEvent,
    sim::{
        rng::{sim_random, sim_random_range},
        wakers::WakeBatch,
    },
};

use super::engine::{NetworkActions, NetworkSimulation};
use super::{
    ConnectionId, NetworkEvent,
    state::{ClogState, CloseReason, InFlight, InFlightPayload, SendChunk},
};

impl NetworkSimulation {
    /// Land every item at the head of `sender`'s flight whose delivery time
    /// has come.
    ///
    /// The event that wakes this names one item, but the flight is the truth:
    /// an item is delivered only from the head, only once its `deliver_at`
    /// has passed, and never while the direction is held by a partition. A
    /// stale event (its item already delivered, or re-timed by a heal) finds
    /// nothing to do. An event never lands an item queued after the one it
    /// names: that item has its own event. Under the CPU model an event
    /// fires later than its item's `deliver_at`, by the CPU time of the poll
    /// that sent it, so the item behind (the RST of a stream closed and
    /// dropped in one poll) can already be due. Faults are judged *now*, at landing, not when the
    /// chunk was put on the wire: a partition or black hole injected while
    /// the bytes were in flight still decides their fate.
    pub(super) fn handle_delivery(
        &mut self,
        sender: ConnectionId,
        seq: u64,
        now: Duration,
        actions: &mut NetworkActions,
        wakes: &mut WakeBatch,
    ) {
        loop {
            let Some(connection) = self.state.connections.get(&sender) else {
                return;
            };
            if connection.in_flight_held_since.is_some() {
                return;
            }
            let Some(head) = connection.in_flight.front() else {
                return;
            };
            if head.seq > seq || head.deliver_at > now {
                return;
            }
            // A partition that somehow reached this direction without freezing
            // the flight (there is no such path today) still holds it here,
            // from this instant, rather than letting the bytes cross the cut.
            if self
                .state
                .connection_partition_clear_at(sender, now)
                .is_some()
            {
                self.hold_in_flight(sender, now);
                return;
            }
            let Some(connection) = self.state.connections.get_mut(&sender) else {
                return;
            };
            let Some(item) = connection.in_flight.pop_front() else {
                return;
            };
            self.land(sender, item.payload, now, actions, wakes);
        }
    }

    /// Put one item that reached its delivery time where it belongs.
    fn land(
        &mut self,
        sender: ConnectionId,
        payload: InFlightPayload,
        now: Duration,
        actions: &mut NetworkActions,
        wakes: &mut WakeBatch,
    ) {
        let Some((black_holed, receiver)) = self.state.connections.get(&sender).map(|connection| {
            (
                connection.flags.send_black_holed(),
                connection.paired_connection,
            )
        }) else {
            return;
        };
        // The item left a black-holed sender: it was acknowledged into that
        // side's window and is gone. No bytes, no EOF, no wake, and the
        // window credit it took is never returned — the reader keeps waiting
        // for data that will never come, and once the window is full the
        // writer waits with it. An RST still crosses: a black hole swallows
        // the stream, never the reset of an endpoint that is gone.
        if black_holed && !matches!(payload, InFlightPayload::Rst) {
            return;
        }
        let receiver_open = receiver
            .and_then(|id| self.state.connections.get(&id))
            .is_some_and(|connection| !connection.flags.is_closed());
        // A receiver that lost power answers the first data or FIN that
        // reaches it with one RST: the peer learns of the death only now.
        if !matches!(payload, InFlightPayload::Rst)
            && let Some(dead) = receiver
            && self
                .state
                .connections
                .get(&dead)
                .is_some_and(|connection| connection.flags.reset_on_arrival())
        {
            if let Some(connection) = self.state.connections.get_mut(&dead) {
                connection.flags.set_reset_on_arrival(false);
            }
            crate::assert_reachable!("network: data reaches a dead endpoint and draws an RST");
            self.put_rst_in_flight(dead, now, actions);
        }
        match payload {
            InFlightPayload::Data(_) if receiver.is_some() && !receiver_open => {
                // Nobody will ever read these bytes, so the kernel of a
                // closed socket answers them with an RST and drops the
                // socket: what it still had queued is gone. The bytes are
                // not acknowledged, so their window credit stays taken and
                // a writer parked on the window wakes to the reset. An
                // endpoint that is reset already has sent its one RST. A
                // black hole swallows this one with the FIN before it.
                if let Some(closed) = receiver
                    && self.close_reason(closed) == CloseReason::Graceful
                {
                    crate::assert_reachable!("network: data reaches a closed socket, RST");
                    self.close_endpoint_locally(closed, wakes);
                    if !self
                        .connection(closed)
                        .is_some_and(|c| c.flags.send_black_holed())
                    {
                        self.put_rst_in_flight(closed, now, actions);
                    }
                }
            }
            InFlightPayload::Data(mut data) => {
                let receiver_reading = receiver
                    .and_then(|id| self.state.connections.get(&id))
                    .is_some_and(|connection| !connection.flags.recv_closed());
                let Some(receiver) = receiver.filter(|_| receiver_reading) else {
                    // A receive-shut peer discards what arrives and
                    // acknowledges it, so the writer is not left waiting on
                    // credits nobody will ever read back.
                    self.release_window(sender, data.len(), wakes);
                    return;
                };
                if let Some(flip_count) = self.maybe_flip_bits(&mut data, now) {
                    crate::assert_reachable!("network: bits flip in a delivered chunk");
                    actions.record(SimFaultEvent::BitFlip {
                        connection_id: receiver.0,
                        flip_count,
                    });
                }
                self.show_taps(sender, receiver, &data);
                if let Some(connection) = self.state.connections.get_mut(&receiver) {
                    connection.receive_buffer.extend(data);
                }
                wakes.push(self.waiters.reads.take(&receiver));
            }
            InFlightPayload::Fin => {
                if let Some(receiver) = receiver.filter(|_| receiver_open)
                    && let Some(connection) = self.state.connections.get_mut(&receiver)
                {
                    connection.flags.set_remote_fin_received(true);
                    wakes.push(self.waiters.reads.take(&receiver));
                }
            }
            InFlightPayload::Rst => {
                if let Some(receiver) = receiver.filter(|_| receiver_open) {
                    crate::assert_reachable!("network: an RST lands on its peer");
                    if self.remote_fin_received(receiver) {
                        crate::assert_reachable!("network: an RST lands behind a FIN");
                        self.shut_send_after_fin(receiver, wakes);
                    } else {
                        wakes.append(self.reset_endpoint(receiver));
                    }
                }
            }
        }
    }

    /// Show the installed taps the bytes that `sender` just delivered to
    /// `receiver`. Both directions of a connection are named by the smaller
    /// endpoint id of the pair.
    fn show_taps(&self, sender: ConnectionId, receiver: ConnectionId, bytes: &[u8]) {
        if self.taps.0.is_empty() {
            return;
        }
        let ips = |id| {
            self.state
                .connections
                .get(&id)
                .and_then(|connection: &super::state::ConnectionState| connection.local_ip)
        };
        let delivered = crate::network::DeliveredBytes {
            connection: sender.0.min(receiver.0),
            sender: sender.0,
            from: ips(sender),
            to: ips(receiver),
            bytes,
        };
        for tap in &self.taps.0 {
            tap(&delivered);
        }
    }

    /// Put `payload` on the wire from `id`, strictly after everything already
    /// in flight, and schedule the event that will land it.
    ///
    /// `at` is the delivery time the sender computed; the flight's FIFO floor
    /// (`last_delivery_at + 1ns`) still applies. Enqueuing into a direction a
    /// partition currently cuts freezes the flight from this instant, which
    /// is how a FIN queued under a partition (the one send that bypasses the
    /// send queue) waits for the heal like everything else.
    fn put_in_flight(
        &mut self,
        id: ConnectionId,
        payload: InFlightPayload,
        at: Duration,
        now: Duration,
        actions: &mut NetworkActions,
    ) {
        let partitioned = self.state.connection_partition_clear_at(id, now).is_some();
        let Some(connection) = self.state.connections.get_mut(&id) else {
            return;
        };
        let deliver_at = connection.last_delivery_at.map_or(at, |last| {
            at.max(last.saturating_add(Duration::from_nanos(1)))
        });
        let seq = connection.next_in_flight_seq;
        connection.next_in_flight_seq += 1;
        connection.last_delivery_at = Some(deliver_at);
        connection.in_flight.push_back(InFlight {
            seq,
            deliver_at,
            payload,
        });
        if partitioned && connection.in_flight_held_since.is_none() {
            connection.in_flight_held_since = Some(now);
        }
        actions.schedule_at(
            deliver_at,
            NetworkEvent::Delivery {
                connection_id: id,
                seq,
            },
        );
    }

    /// Freeze `id`'s flight as of `now`. Idempotent while held.
    fn hold_in_flight(&mut self, id: ConnectionId, now: Duration) {
        if let Some(connection) = self.state.connections.get_mut(&id)
            && connection.in_flight_held_since.is_none()
            && !connection.in_flight.is_empty()
        {
            connection.in_flight_held_since = Some(now);
        }
    }

    /// A partition just went up: freeze the flight of every direction it
    /// cuts. Bytes on the wire when a cut lands do not cross it.
    pub(super) fn hold_partitioned_in_flight(&mut self, now: Duration) {
        let cut = self
            .state
            .connections
            .iter()
            .filter(|(id, connection)| {
                connection.in_flight_held_since.is_none()
                    && !connection.in_flight.is_empty()
                    && self
                        .state
                        .connection_partition_clear_at(**id, now)
                        .is_some()
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in cut {
            self.hold_in_flight(id, now);
        }
    }

    /// Thaw every held flight whose partitions have all healed.
    ///
    /// Each item is re-timed by the time the direction spent cut and its
    /// delivery event re-scheduled; the FIFO floor moves with it, so a chunk
    /// sent after the heal still lands behind the last one that was frozen.
    fn release_held_in_flight(&mut self, now: Duration, actions: &mut NetworkActions) {
        let thawed = self
            .state
            .connections
            .iter()
            .filter_map(|(id, connection)| {
                connection.in_flight_held_since.and_then(|since| {
                    self.state
                        .connection_partition_clear_at(*id, now)
                        .is_none()
                        .then_some((*id, since))
                })
            })
            .collect::<Vec<_>>();
        for (id, since) in thawed {
            let Some(connection) = self.state.connections.get_mut(&id) else {
                continue;
            };
            let shift = now.saturating_sub(since);
            connection.in_flight_held_since = None;
            connection.last_delivery_at = connection
                .last_delivery_at
                .map(|last| last.saturating_add(shift));
            for item in &mut connection.in_flight {
                item.deliver_at = item.deliver_at.saturating_add(shift);
                actions.schedule_at(
                    item.deliver_at,
                    NetworkEvent::Delivery {
                        connection_id: id,
                        seq: item.seq,
                    },
                );
            }
        }
    }

    fn calculate_flip_bit_count(random_value: u32, min_bits: u32, max_bits: u32) -> u32 {
        if random_value == 0 {
            return max_bits.min(32);
        }
        (1 + random_value.leading_zeros()).clamp(min_bits, max_bits)
    }

    /// Roll the bit-flip coin for `data`, about to land, and corrupt it on a
    /// hit. Returns how many bits flipped.
    pub(super) fn maybe_flip_bits(&mut self, data: &mut [u8], now: Duration) -> Option<usize> {
        let chaos = &self.state.config.chaos;
        if data.is_empty()
            || now.saturating_sub(self.last_bit_flip_time) < chaos.bit_flip_cooldown
            || !crate::buggify_with_prob!(chaos.bit_flip_probability)
        {
            return None;
        }
        let count = Self::calculate_flip_bit_count(
            sim_random::<u32>(),
            chaos.bit_flip_min_bits,
            chaos.bit_flip_max_bits,
        );
        let mut positions = BTreeSet::new();
        for _ in 0..count {
            let raw_byte = sim_random::<u64>();
            let raw_bit = sim_random::<u64>();
            let len = u64::try_from(data.len()).expect("buffer length fits in u64");
            let byte = usize::try_from(raw_byte % len).expect("index is bounded by buffer length");
            let bit = usize::try_from(raw_bit % 8).expect("bit index is below eight");
            if positions.insert((byte, bit)) {
                data[byte] ^= 1 << bit;
            }
        }
        self.last_bit_flip_time = now;
        Some(positions.len())
    }

    pub(super) fn handle_process_send_buffer(
        &mut self,
        id: ConnectionId,
        now: Duration,
        actions: &mut NetworkActions,
        wakes: &mut WakeBatch,
    ) {
        if self.connection(id).is_none_or(|connection| {
            (connection.flags.is_closed() || connection.flags.send_closed())
                && !connection.flags.graceful_close_pending()
        }) {
            self.discard_send_queue(id);
            if let Some(connection) = self.state.connections.get_mut(&id) {
                connection.flags.set_send_in_progress(false);
                connection.flags.set_send_stalled(false);
            }
            Self::take_waiter(&mut self.waiters.send_buffers, id, wakes);
            return;
        }
        // Only queued bytes can stall: with nothing to send there is nothing a
        // partition could reorder, and the normal path is what releases the
        // send-in-progress flag and any pending FIN.
        let has_queued_bytes = self
            .connection(id)
            .is_some_and(|connection| !connection.send_buffer.is_empty());
        if has_queued_bytes && self.state.connection_partition_clear_at(id, now).is_some() {
            self.stall_partitioned_send(id);
        } else {
            self.handle_normal_send(id, now, actions);
        }
    }

    /// Hold a queued send until every partition blocking it has healed.
    ///
    /// A partition must never punch a hole in an established byte stream. The
    /// queued chunk stays at the front of the send buffer, so the peer either
    /// sees the original bytes in order once the partition heals, or sees the
    /// connection fail — never a later chunk silently filling the gap left by
    /// an earlier one. `FoundationDB` models the same thing: `SimClogging` turns
    /// a clogged pair into added delay (`getRecvDelay` clamps to
    /// `clogPairUntil`), and only an explicit disconnect fails the connection.
    ///
    /// Send-window waiters are deliberately left registered: no window is
    /// released while the stream is stalled (nothing reaches the peer's
    /// reader), so writers keep seeing backpressure until the bytes land and
    /// are read.
    ///
    /// A stalled connection owns no scheduled work. It is re-driven by
    /// [`resume_after_heal`](Self::resume_after_heal) when the partitions
    /// blocking it heal, whether that happens at their deadline or earlier.
    fn stall_partitioned_send(&mut self, id: ConnectionId) {
        if let Some(connection) = self.state.connections.get_mut(&id) {
            connection.flags.set_send_stalled(true);
        }
    }

    /// Re-drive every direction whose blocking partitions have healed: thaw
    /// what was frozen in flight, then resume the stalled send queue behind
    /// it. A connect whose handshake waited goes on too.
    ///
    /// Runs from each partition-clearing path, so a stream stalled by a
    /// partition that is healed early releases its bytes early instead of
    /// waiting out the deadline it stalled under. Consumes no randomness: the
    /// thawed items keep the latency they sampled, and the queued chunk
    /// samples its own when its `ProcessSendBuffer` runs, as it always did.
    pub(super) fn resume_after_heal(&mut self, now: Duration, actions: &mut NetworkActions) {
        self.release_held_in_flight(now, actions);
        if self.has_released_connect(now) {
            actions.schedule_at(now, NetworkEvent::ConnectsReleased);
        }
        let resumed = self
            .state
            .connections
            .iter()
            .filter(|(id, connection)| {
                connection.flags.send_stalled()
                    && self
                        .state
                        .connection_partition_clear_at(**id, now)
                        .is_none()
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in resumed {
            if let Some(connection) = self.state.connections.get_mut(&id) {
                connection.flags.set_send_stalled(false);
            }
            actions.schedule_at(now, NetworkEvent::ProcessSendBuffer { connection_id: id });
        }
    }

    fn handle_normal_send(
        &mut self,
        id: ConnectionId,
        now: Duration,
        actions: &mut NetworkActions,
    ) {
        let partial_max = self.state.config.chaos.partial_write_max_bytes;
        let Some(connection) = self.state.connections.get_mut(&id) else {
            return;
        };
        let Some(SendChunk { mut data, ready_at }) = connection.send_buffer.pop_front() else {
            connection.flags.set_send_in_progress(false);
            if connection.flags.graceful_close_pending() {
                connection.flags.set_graceful_close_pending(false);
                self.put_fin_in_flight(id, now, actions);
            }
            return;
        };
        // No window is released here: the bytes have only moved from the
        // queue onto the wire, and they stay charged to the writer until the
        // peer's application reads them.
        if crate::buggify!() && !data.is_empty() {
            let max_send = data.len().min(partial_max);
            // At least one byte goes out: an empty chunk would consume a
            // sequence number and a delivery event and wake the reader for
            // nothing.
            let truncate_to = sim_random_range(1..max_send + 1);
            if truncate_to < data.len() {
                crate::assert_reachable!("network: a write goes out partially");
                connection.send_buffer.push_front(SendChunk {
                    data: data.split_off(truncate_to),
                    ready_at,
                });
            }
        }
        let queue_drained = connection.send_buffer.is_empty();
        let close_pending = connection.flags.graceful_close_pending();
        let paired = connection.paired_connection.is_some();
        // Every chunk samples its own latency: the chunks of a burst, the two
        // parts of a partial write and the slices of a vectored write each
        // cross the link. The FIFO floor in `put_in_flight` keeps a chunk
        // with a shorter sample behind the one before it.
        let at = now.max(ready_at).saturating_add(self.sample_link_delay(id));
        if paired {
            self.put_in_flight(id, InFlightPayload::Data(data), at, now, actions);
        }
        let Some(connection) = self.state.connections.get_mut(&id) else {
            return;
        };
        if queue_drained {
            connection.flags.set_send_in_progress(false);
            if close_pending {
                connection.flags.set_graceful_close_pending(false);
                self.put_fin_in_flight(id, now, actions);
            }
        } else {
            actions.schedule_at(now, NetworkEvent::ProcessSendBuffer { connection_id: id });
        }
    }

    /// The time one segment that `id` sends now takes to its peer, whatever
    /// the segment is: a chunk of data, a FIN or an RST.
    fn sample_link_delay(&self, id: ConnectionId) -> Duration {
        self.sample_segment_delay(self.link_quality(id))
    }

    /// The time one segment takes on a link of this quality. One draw of the
    /// write latency, plus the fixed latency of the link, times the gray
    /// failure of the slower end.
    pub(super) fn sample_segment_delay(&self, (extra, slowness): (Duration, u32)) -> Duration {
        crate::network::sample_latency(&self.state.config.write_latency)
            .saturating_add(extra)
            .saturating_mul(slowness)
    }

    /// The link from `id` to its peer.
    pub(super) fn link_quality(&self, id: ConnectionId) -> (Duration, u32) {
        let (local, remote) = self
            .connection(id)
            .map_or((None, None), |c| (c.local_ip, c.remote_ip));
        self.link_quality_between(local, remote)
    }

    /// The link from `local` to `remote`: the fixed latency of the pair, and
    /// the factor by which the slower of its two ends slows every segment.
    pub(super) fn link_quality_between(
        &self,
        local: Option<IpAddr>,
        remote: Option<IpAddr>,
    ) -> (Duration, u32) {
        let extra = local
            .zip(remote)
            .and_then(|pair| self.state.pair_latencies.get(&pair).copied())
            .unwrap_or(Duration::ZERO);
        let slowness = [local, remote]
            .into_iter()
            .flatten()
            .map(|ip| self.state.slow_factor(ip))
            .max()
            .unwrap_or(1);
        (extra, slowness)
    }

    /// Put `id`'s FIN on the wire, behind every data chunk in flight.
    pub(super) fn put_fin_in_flight(
        &mut self,
        id: ConnectionId,
        now: Duration,
        actions: &mut NetworkActions,
    ) {
        self.put_last_in_flight(id, InFlightPayload::Fin, now, actions);
    }

    /// Put `id`'s RST on the wire, behind every item in flight. An endpoint
    /// that its peer reset already is silent.
    pub(super) fn put_rst_in_flight(
        &mut self,
        id: ConnectionId,
        now: Duration,
        actions: &mut NetworkActions,
    ) {
        if self.connection(id).is_some_and(|c| c.flags.peer_reset()) {
            return;
        }
        self.put_last_in_flight(id, InFlightPayload::Rst, now, actions);
    }

    /// Put the FIN or the RST that ends `id`'s stream on the wire. It crosses
    /// the link like a chunk of data, so a peer never learns of a close or a
    /// death sooner than the link could tell it.
    fn put_last_in_flight(
        &mut self,
        id: ConnectionId,
        payload: InFlightPayload,
        now: Duration,
        actions: &mut NetworkActions,
    ) {
        if self
            .connection(id)
            .is_none_or(|connection| connection.paired_connection.is_none())
        {
            return;
        }
        let delay = self.sample_link_delay(id).max(Duration::from_nanos(1));
        self.put_in_flight(id, payload, now.saturating_add(delay), now, actions);
    }

    /// Sample a clog duration and return the deadline at which a clog
    /// starting `now` clears.
    fn sample_clog_deadline(&self, now: Duration) -> Duration {
        let duration = crate::network::sample_duration(&self.state.config.chaos.clog_duration);
        now.saturating_add(duration)
    }

    fn is_clogged(
        clogs: &BTreeMap<ConnectionId, ClogState>,
        id: ConnectionId,
        now: Duration,
    ) -> bool {
        clogs.get(&id).is_some_and(|c| now < c.expires_at)
    }

    /// Hold `id`'s writes until `deadline`, keeping a later deadline already
    /// in force (FDB `clogSendFor`: `u = max(u, now + t)`).
    pub(crate) fn clog_write_until(
        &mut self,
        id: ConnectionId,
        deadline: Duration,
    ) -> NetworkActions {
        let mut actions = NetworkActions::default();
        let clog = self.state.connection_clogs.entry(id).or_insert(ClogState {
            expires_at: deadline,
        });
        if clog.expires_at > deadline {
            return actions;
        }
        clog.expires_at = deadline;
        actions.schedule_at(
            deadline,
            NetworkEvent::ClogClear {
                connection_id: id,
                expected_deadline: deadline,
            },
        );
        actions
    }

    /// Clog `id`'s writes for one `clog_duration` draw from `now`.
    pub(crate) fn clog_write(&mut self, id: ConnectionId, now: Duration) -> NetworkActions {
        let deadline = self.sample_clog_deadline(now);
        self.clog_write_until(id, deadline)
    }

    pub(crate) fn is_write_clogged(&self, id: ConnectionId, now: Duration) -> bool {
        Self::is_clogged(&self.state.connection_clogs, id, now)
    }

    pub(crate) fn register_write_clog(&mut self, id: ConnectionId, waker: &Waker) -> bool {
        if self
            .connection(id)
            .is_none_or(|connection| connection.flags.is_closed())
        {
            return false;
        }
        self.waiters.write_clogs.register(id, waker);
        true
    }

    /// Hold `id`'s reads until `deadline`, keeping a later deadline already
    /// in force (FDB `clogRecvFor`).
    pub(crate) fn clog_read_until(
        &mut self,
        id: ConnectionId,
        deadline: Duration,
    ) -> NetworkActions {
        let mut actions = NetworkActions::default();
        let clog = self.state.read_clogs.entry(id).or_insert(ClogState {
            expires_at: deadline,
        });
        if clog.expires_at > deadline {
            return actions;
        }
        clog.expires_at = deadline;
        actions.schedule_at(
            deadline,
            NetworkEvent::ReadClogClear {
                connection_id: id,
                expected_deadline: deadline,
            },
        );
        actions
    }

    /// Clog `id`'s reads for one `clog_duration` draw from `now`.
    pub(crate) fn clog_read(&mut self, id: ConnectionId, now: Duration) -> NetworkActions {
        let deadline = self.sample_clog_deadline(now);
        self.clog_read_until(id, deadline)
    }

    pub(crate) fn is_read_clogged(&self, id: ConnectionId, now: Duration) -> bool {
        Self::is_clogged(&self.state.read_clogs, id, now)
    }

    pub(crate) fn register_read_clog(&mut self, id: ConnectionId, waker: &Waker) -> bool {
        if self
            .connection(id)
            .is_none_or(|connection| connection.flags.is_closed())
        {
            return false;
        }
        self.waiters.read_clogs.register(id, waker);
        true
    }
}
