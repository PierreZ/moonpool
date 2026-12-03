//! The small system of the website: a transfer of money.
//!
//! One [`Bank`] process keeps a ledger in a file: one record per transfer
//! that it applied, one sector per record, and `sync_all` on each record
//! before it answers. Alice starts with [`START`]; her balance is `START`
//! less the amounts of the ledger. At boot the bank reads the ledger back
//! and keeps each record that passes its check word.
//!
//! One [`Customer`] workload pays [`AMOUNT`] from Alice [`TRANSFERS`] times.
//! Each transfer has an id. When no answer comes back in time, the customer
//! sends the same transfer again, with the same id. The bank knows the ids of
//! its ledger, so it applies a transfer one time and answers "ok" to each
//! copy. [`LedgerInvariant`] checks that, from the trace events alone: Alice
//! never pays more than one amount per transfer.
//!
//! The planted bug ([`RunConfig::bug`](crate::RunConfig)): the bank does not
//! look at the id. A reply that is lost, or a crash between the sync and the
//! reply, makes the customer send the transfer again, and Alice pays two
//! times.
//!
//! Each fact that a picture of the site needs is an ordinary `tracing` event:
//! `msg_send` and `msg_recv` for each message, `bank_boot`, `bank_stop`,
//! `ledger_written`, `ledger_synced`, `transfer_applied`,
//! `transfer_duplicate` and `reply_dropped` on the bank, `transfer_started`,
//! `call_timed_out`, `transfer_done` and `transfer_gave_up` on the customer. The code has no
//! drawing code.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use futures::io::{AsyncReadExt, AsyncWriteExt};
use moonpool_sim::{
    Invariant, NetworkProvider, OpenOptions, Process, SimContext, SimulationError,
    SimulationResult, StorageFile, StorageProvider, TcpListenerTrait, TimeError, TimeProvider,
    TraceQuery, Workload, assert_always, assert_reachable, assert_sometimes, buggify, hint,
};

/// The messages of the scenario's coverage checks (`assert_sometimes!` and
/// `assert_reachable!`), in the order of the code. A seed set that leaves
/// one of them unhit did not test that path. `tests/engine.rs` checks that
/// this list matches the code.
pub const CHECKS: &[&str] = &[
    "the bank boots with a ledger",
    "the bank drops a damaged frame",
    "the bank sees a transfer two times",
    "a transfer needs a second try",
    "a transfer gets no answer",
];

/// The group name of the bank.
pub const BANK: &str = "bank";
/// The name of the customer workload.
pub const CUSTOMER: &str = "customer";
/// How many transfers the customer makes in one run.
pub const TRANSFERS: u64 = 6;
/// What Alice has before the first transfer.
pub const START: u64 = 100;
/// The amount of each transfer.
pub const AMOUNT: u64 = 10;
/// How many times the customer sends one transfer before it gives up.
pub const TRIES: u32 = 4;
/// The ledger of the bank: record `n` is sector `n`.
const FILE: &str = "ledger.log";
/// One record of the ledger fills one sector, so a crash decides its fate whole.
const SECTOR: usize = 512;
/// How long the customer waits for one answer.
const TIMEOUT: Duration = Duration::from_millis(400);
/// How long the customer waits between two transfers.
const PAUSE: Duration = Duration::from_millis(120);

/// The two kinds of message on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Pay = 1,
    PayOk = 2,
}

impl Op {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Pay),
            2 => Some(Self::PayOk),
            _ => None,
        }
    }

    /// The name of the message in the trace events.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pay => "pay",
            Self::PayOk => "pay_ok",
        }
    }
}

/// One message: what it is, its request id, and the transfer it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) op: Op,
    /// The id of this request: each try of a transfer has its own.
    pub(crate) rid: u64,
    /// The id of the transfer: each try of a transfer has the same.
    pub(crate) transfer: u64,
    pub(crate) amount: u64,
}

const FRAME_LEN: usize = 33;

fn word(bytes: &[u8], at: usize) -> u64 {
    let mut b = [0; 8];
    b.copy_from_slice(&bytes[at..at + 8]);
    u64::from_be_bytes(b)
}

impl Frame {
    /// Encode with a check word, so a flipped bit makes the frame invalid.
    pub(crate) fn encode(self) -> [u8; FRAME_LEN] {
        let mut out = [0; FRAME_LEN];
        out[0] = self.op as u8;
        out[1..9].copy_from_slice(&self.rid.to_be_bytes());
        out[9..17].copy_from_slice(&self.transfer.to_be_bytes());
        out[17..25].copy_from_slice(&self.amount.to_be_bytes());
        out[25..33].copy_from_slice(&self.check().to_be_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8; FRAME_LEN]) -> Option<Self> {
        let frame = Self {
            op: Op::from_byte(bytes[0])?,
            rid: word(bytes, 1),
            transfer: word(bytes, 9),
            amount: word(bytes, 17),
        };
        (word(bytes, 25) == frame.check()).then_some(frame)
    }

    fn check(self) -> u64 {
        !(self.rid ^ self.transfer.rotate_left(17) ^ self.amount.rotate_left(33) ^ self.op as u64)
    }
}

/// The id of the message that answers request `rid` (a request has `2 * rid`).
fn reply_id(rid: u64) -> u64 {
    rid * 2 + 1
}

const RECORD_LEN: usize = 24;

/// One record of the ledger: the transfer, its amount and a check word.
fn encode_record(transfer: u64, amount: u64) -> [u8; RECORD_LEN] {
    let mut out = [0; RECORD_LEN];
    out[..8].copy_from_slice(&transfer.to_be_bytes());
    out[8..16].copy_from_slice(&amount.to_be_bytes());
    out[16..].copy_from_slice(&(!(transfer ^ amount.rotate_left(29))).to_be_bytes());
    out
}

fn decode_record(bytes: &[u8; RECORD_LEN]) -> Option<(u64, u64)> {
    let (transfer, amount) = (word(bytes, 0), word(bytes, 8));
    (word(bytes, 16) == !(transfer ^ amount.rotate_left(29))).then_some((transfer, amount))
}

/// The ledger in memory: what the bank read from its file at boot, and each
/// record it wrote since.
#[derive(Debug, Default)]
struct Ledger {
    /// The ids of the transfers of the ledger.
    transfers: BTreeSet<u64>,
    /// The id of each record, in the order of the file. With the planted
    /// bug an id can be there two times.
    records: Vec<u64>,
    /// The sum of the amounts of the records.
    paid: u64,
    /// The sector of the next record.
    next: u64,
}

impl Ledger {
    fn alice(&self) -> u64 {
        START.saturating_sub(self.paid)
    }

    fn add(&mut self, transfer: u64, amount: u64) {
        self.transfers.insert(transfer);
        self.records.push(transfer);
        self.paid += amount;
    }

    /// The ids of the records, as one field of a trace event.
    fn ids(&self) -> String {
        let ids: Vec<String> = self.records.iter().map(u64::to_string).collect();
        ids.join(" ")
    }
}

/// The bank: the system under test.
pub struct Bank {
    /// The planted bug: the bank does not look at the id of a transfer.
    pub bug: bool,
}

impl Bank {
    /// Read the ledger and keep each valid record. A sector that a crash
    /// lost or damaged fails its check word and does not count; the next
    /// record goes after the last valid one.
    async fn load<F: StorageFile>(file: &F) -> SimulationResult<Ledger> {
        let size = file.size().await.map_err(|e| io_error(&e))?;
        let mut ledger = Ledger::default();
        let sectors = size / SECTOR as u64;
        for sector in 0..sectors {
            let mut bytes = [0; RECORD_LEN];
            file.read_at(sector * SECTOR as u64, &mut bytes)
                .await
                .map_err(|e| io_error(&e))?;
            if let Some((transfer, amount)) = decode_record(&bytes) {
                ledger.add(transfer, amount);
                ledger.next = sector + 1;
            }
        }
        Ok(ledger)
    }

    /// Write one record and make it durable.
    async fn append<F: StorageFile>(
        file: &F,
        ledger: &mut Ledger,
        transfer: u64,
        amount: u64,
    ) -> SimulationResult<()> {
        let sector = ledger.next;
        let mut record = [0; SECTOR];
        record[..RECORD_LEN].copy_from_slice(&encode_record(transfer, amount));
        let written = file
            .write_at(sector * SECTOR as u64, &record)
            .await
            .map_err(|e| io_error(&e))?;
        if written < SECTOR {
            return Err(SimulationError::InvalidState(format!(
                "ledger file: short write of {written} bytes"
            )));
        }
        tracing::info!(sector, "ledger_written");
        // The record is in the page cache, not on the disk.
        hint!("bank: transfer written, not synced").await;
        file.sync_all().await.map_err(|e| io_error(&e))?;
        tracing::info!(sector, "ledger_synced");
        ledger.next = sector + 1;
        ledger.add(transfer, amount);
        Ok(())
    }
}

fn io_error(error: &std::io::Error) -> SimulationError {
    SimulationError::InvalidState(format!("ledger file: {error}"))
}

#[async_trait]
impl Process for Bank {
    fn name(&self) -> &'static str {
        BANK
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let storage = ctx.storage();
        let file = storage
            .open(FILE, OpenOptions::new().read(true).write(true).create(true))
            .await
            .map_err(|e| io_error(&e))?;
        storage.sync_dir(".").await.map_err(|e| io_error(&e))?;
        let mut ledger = Self::load(&file).await?;
        assert_sometimes!(ledger.next > 0, "the bank boots with a ledger");
        tracing::info!(alice = ledger.alice(), ledger = %ledger.ids(), "bank_boot");

        let listener = ctx.network().bind(ctx.my_ip()).await?;
        let shutdown = ctx.shutdown().clone();
        loop {
            let accepted = moonpool_sim::select! {
                result = listener.accept() => result,
                () = shutdown.cancelled() => break,
            };
            let Ok((mut stream, peer)) = accepted else {
                continue;
            };
            let mut bytes = [0; FRAME_LEN];
            let read = moonpool_sim::select! {
                result = stream.read_exact(&mut bytes) => result,
                () = shutdown.cancelled() => break,
            };
            if read.is_err() {
                continue;
            }
            let Some(request) = Frame::decode(&bytes) else {
                // A flipped bit: the check word does not match. Only the
                // bit_flip network family reaches this line.
                assert_reachable!("the bank drops a damaged frame");
                continue;
            };
            if request.op != Op::Pay {
                continue;
            }
            let peer = peer.split(':').next().unwrap_or(&peer).to_string();
            tracing::info!(msg = request.rid * 2, from = %peer, kind = request.op.label(), "msg_recv");

            // The same transfer can come two times: the customer sends it
            // again when the first answer is lost. The id tells the bank.
            let known = ledger.transfers.contains(&request.transfer);
            assert_sometimes!(known, "the bank sees a transfer two times");
            if known && !self.bug {
                tracing::info!(
                    transfer = request.transfer,
                    alice = ledger.alice(),
                    "transfer_duplicate"
                );
            } else {
                Self::append(&file, &mut ledger, request.transfer, request.amount).await?;
                tracing::info!(
                    transfer = request.transfer,
                    alice = ledger.alice(),
                    "transfer_applied"
                );
            }
            // The transfer is on disk and the customer does not know yet.
            hint!("bank: transfer durable, reply not sent").await;
            // A lost answer: the customer must live with a silent bank.
            if buggify!() {
                tracing::info!(msg = reply_id(request.rid), "reply_dropped");
                continue;
            }
            let reply = Frame {
                op: Op::PayOk,
                ..request
            };
            tracing::info!(msg = reply_id(request.rid), to = %peer, kind = reply.op.label(), "msg_send");
            let _ = stream.write_all(&reply.encode()).await;
        }
        // A graceful reboot: the bank stops serving before the kill.
        tracing::info!("bank_stop");
        Ok(())
    }
}

/// The customer of the bank: the test driver.
#[derive(Debug, Default)]
pub struct Customer {
    next_rid: u64,
}

/// One request and its answer, bounded by [`TIMEOUT`]. `tries` is the number
/// of this try of the transfer: the event of the request carries it.
async fn call(ctx: &SimContext, bank: &str, frame: Frame, tries: u32) -> Option<Frame> {
    let exchange = async {
        let mut stream = ctx.network().connect(bank).await.ok()?;
        tracing::info!(msg = frame.rid * 2, to = %bank, kind = frame.op.label(), transfer = frame.transfer, tries, "msg_send");
        stream.write_all(&frame.encode()).await.ok()?;
        let mut bytes = [0; FRAME_LEN];
        stream.read_exact(&mut bytes).await.ok()?;
        let answer = Frame::decode(&bytes).filter(|a| a.rid == frame.rid)?;
        tracing::info!(msg = reply_id(frame.rid), from = %bank, kind = answer.op.label(), "msg_recv");
        Some(answer)
    };
    match ctx.time().timeout(TIMEOUT, exchange).await {
        Ok(answer) => answer,
        Err(TimeError::Elapsed) => {
            // The call waited to the end of its timeout.
            tracing::info!(to = %bank, transfer = frame.transfer, "call_timed_out");
            None
        }
        // The simulator ended the timer (shutdown).
        Err(_) => None,
    }
}

#[async_trait]
impl Workload for Customer {
    fn name(&self) -> &'static str {
        CUSTOMER
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let Some(bank) = ctx.topology().ips_in_group(BANK).into_iter().next() else {
            return Err(SimulationError::InvalidState("no bank".into()));
        };
        for transfer in 1..=TRANSFERS {
            tracing::info!(transfer, amount = AMOUNT, "transfer_started");
            let mut tries = 0;
            let done = loop {
                tries += 1;
                self.next_rid += 1;
                let frame = Frame {
                    op: Op::Pay,
                    rid: self.next_rid,
                    transfer,
                    amount: AMOUNT,
                };
                if call(ctx, &bank, frame, tries).await.is_some() {
                    break true;
                }
                if tries == TRIES {
                    break false;
                }
                let _ = ctx.time().sleep(PAUSE).await;
            };
            if done {
                assert_sometimes!(tries > 1, "a transfer needs a second try");
                tracing::info!(transfer, tries, "transfer_done");
            } else {
                assert_reachable!("a transfer gets no answer");
                tracing::info!(transfer, tries, "transfer_gave_up");
            }
            let _ = ctx.time().sleep(PAUSE).await;
        }
        Ok(())
    }
}

/// The rule of the invariant, fed with two events of the bank in order:
/// `transfer_applied`, with the id of the transfer that Alice paid, and
/// `bank_boot`, with the ids of the records that the bank read from its
/// file. No id is paid two times. The invariant and the site's engine (which
/// marks the first event that breaks it) share it.
///
/// The rule starts again from the file at each boot. A crash can keep a
/// record that the bank wrote and did not report, and can lose a record that
/// was not durable: the two are correct, and the file shows what Alice paid.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OncePerTransfer {
    paid: BTreeMap<u64, u32>,
}

impl OncePerTransfer {
    /// Take one event: its name, its `transfer` field and its `ledger`
    /// field. `false` means that Alice paid one transfer two times.
    pub fn observe(&mut self, name: &str, transfer: u64, ledger: &str) -> bool {
        match name {
            "transfer_applied" => self.pay(transfer),
            "bank_boot" => {
                self.paid.clear();
                // Each id is counted, also after the first one that is there
                // two times.
                let mut once = true;
                for id in ledger.split(' ').filter_map(|id| id.parse().ok()) {
                    once &= self.pay(id);
                }
                once
            }
            _ => true,
        }
    }

    fn pay(&mut self, transfer: u64) -> bool {
        let count = self.paid.entry(transfer).or_default();
        *count += 1;
        *count == 1
    }
}

/// The events that [`OncePerTransfer`] reads.
pub const RULE_EVENTS: [&str; 2] = ["transfer_applied", "bank_boot"];

/// The safety property of the bank, checked from the trace events: Alice
/// pays each transfer one time.
#[derive(Default)]
pub struct LedgerInvariant {
    rule: RefCell<OncePerTransfer>,
    cursors: [Cell<usize>; 2],
}

/// The message of the invariant's assertion.
pub const INVARIANT: &str = "Alice pays each transfer one time";

impl Invariant for LedgerInvariant {
    fn name(&self) -> &'static str {
        "alice_pays_each_transfer_one_time"
    }

    fn observe(&self, query: &dyn TraceQuery, _sim_time_ms: u64) {
        // Merge the two streams of the bank in event order.
        let mut events = Vec::new();
        for (name, cursor) in RULE_EVENTS.iter().zip(&self.cursors) {
            events.extend(query.since(name, cursor));
        }
        events.sort_by_key(|e| e.seq);
        let mut rule = self.rule.borrow_mut();
        for event in events {
            let once = rule.observe(
                &event.name,
                event.u64("transfer").unwrap_or(0),
                event.str("ledger").unwrap_or(""),
            );
            assert_always!(once, "Alice pays each transfer one time");
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The trace events of the scenario that a run records.
pub const EVENTS: &[&str] = &[
    "bank_boot",
    "bank_stop",
    "ledger_written",
    "ledger_synced",
    "reply_dropped",
    "call_timed_out",
    "msg_send",
    "msg_recv",
    "transfer_started",
    "transfer_applied",
    "transfer_duplicate",
    "transfer_done",
    "transfer_gave_up",
];

#[cfg(test)]
mod tests {
    use super::{Frame, OncePerTransfer, Op, decode_record, encode_record, reply_id};

    #[test]
    fn a_frame_roundtrips_and_a_flipped_bit_is_refused() {
        let frame = Frame {
            op: Op::Pay,
            rid: 7,
            transfer: 3,
            amount: 10,
        };
        let mut bytes = frame.encode();
        assert_eq!(Frame::decode(&bytes), Some(frame));
        bytes[12] ^= 0x10;
        assert_eq!(Frame::decode(&bytes), None);
    }

    #[test]
    fn a_ledger_record_roundtrips_and_damage_is_refused() {
        let mut bytes = encode_record(5, 10);
        assert_eq!(decode_record(&bytes), Some((5, 10)));
        bytes[0] ^= 1;
        assert_eq!(decode_record(&bytes), None);
        assert_eq!(decode_record(&[0; 24]), None);
    }

    #[test]
    fn a_reply_id_never_meets_a_request_id() {
        for rid in 1..100 {
            assert_eq!(reply_id(rid) % 2, 1);
            assert_ne!(reply_id(rid), rid * 2);
        }
    }

    #[test]
    fn alice_pays_one_amount_per_transfer_and_a_second_one_breaks_the_rule() {
        let mut rule = OncePerTransfer::default();
        assert!(rule.observe("bank_boot", 0, ""));
        assert!(rule.observe("transfer_applied", 1, ""));
        // A crash kept a record that the bank did not report: the boot shows it.
        assert!(rule.observe("bank_boot", 0, "1 2"));
        // The same transfer, and Alice pays again.
        assert!(!rule.observe("transfer_applied", 2, ""));
        assert!(rule.observe("transfer_done", 2, ""));
        // A record that a crash lost is applied again: one payment.
        assert!(rule.observe("bank_boot", 0, "1"));
        assert!(rule.observe("transfer_applied", 2, ""));
        // A transfer that was never paid does not hide a second payment of
        // the next one.
        let mut rule = OncePerTransfer::default();
        assert!(rule.observe("transfer_applied", 2, ""));
        assert!(!rule.observe("transfer_applied", 2, ""));
        // The file of a bank with the bug holds an id two times.
        assert!(!rule.observe("bank_boot", 0, "1 3 3"));
    }
}
