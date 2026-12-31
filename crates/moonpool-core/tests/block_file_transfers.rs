//! `BlockFile` against a deliberately awkward `StorageFile`.
//!
//! `StorageFile` may move fewer bytes than asked for, and a file with
//! direct-I/O constraints may refuse any request that is misaligned. Those two
//! rules interact: the obvious continuation after a short transfer — resume at
//! `offset + moved`, with the rest of the buffer — is exactly what the file
//! then refuses.
//!
//! The fake here holds both rules at once. Its three alignments differ, so no
//! single number stands in for all of them, and a naive continuation violates
//! at least one; and it refuses every misaligned request outright instead of
//! quietly serving it, so a `BlockFile` that issued one would fail rather than
//! pass by luck.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::io::{AsyncRead, AsyncSeek, AsyncWrite};
use moonpool_core::{AlignedBuf, BlockFile, IoConstraints, StorageFile};

/// Offsets must be 4 KiB aligned...
const OFFSET_ALIGNMENT: u64 = 4096;
/// ...lengths only 512-byte aligned...
const LENGTH_ALIGNMENT: usize = 512;
/// ...and buffers only 512-byte aligned. A 512-byte short transfer is
/// therefore perfectly legal for this file, and resuming from it would
/// violate the offset alignment.
const MEMORY_ALIGNMENT: usize = 512;

/// The awkward short count the first transfer returns.
const SHORT_COUNT: usize = 512;

/// One request the fake was asked to serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Request {
    offset: u64,
    len: usize,
    /// Whether every one of the three alignments was satisfied.
    aligned: bool,
}

#[derive(Debug, Default)]
struct FakeState {
    bytes: Vec<u8>,
    requests: Vec<Request>,
    /// How many bytes the next transfers move; every later one is complete.
    short: VecDeque<usize>,
}

/// A `StorageFile` with non-trivial constraints and an awkward first transfer.
#[derive(Debug, Clone)]
struct AwkwardFile {
    state: Arc<Mutex<FakeState>>,
    constraints: IoConstraints,
}

impl AwkwardFile {
    fn new(size: usize) -> Self {
        Self::with_constraints(
            size,
            IoConstraints::new(OFFSET_ALIGNMENT, LENGTH_ALIGNMENT, MEMORY_ALIGNMENT),
        )
    }

    fn with_constraints(size: usize, constraints: IoConstraints) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                bytes: vec![0; size],
                short: VecDeque::from([SHORT_COUNT]),
                ..FakeState::default()
            })),
            constraints,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state
            .lock()
            .expect("Mutex poisoned: prior test panicked")
    }

    /// Record a request, refuse it if misaligned, and decide how many bytes it
    /// moves: the first transfers are short, every later one is complete.
    fn admit(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let aligned = self.constraints.check(offset, buf).is_ok();
        let mut state = self.state();
        state.requests.push(Request {
            offset,
            len: buf.len(),
            aligned,
        });
        if !aligned {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "misaligned request refused by the device",
            ));
        }
        Ok(state
            .short
            .pop_front()
            .map_or(buf.len(), |moved| moved.min(buf.len())))
    }
}

impl StorageFile for AwkwardFile {
    fn constraints(&self) -> IoConstraints {
        self.constraints
    }

    fn is_direct_io(&self) -> bool {
        true
    }

    fn read_at(
        &self,
        offset: u64,
        buf: &mut [u8],
    ) -> impl Future<Output = io::Result<usize>> + Send {
        std::future::ready(self.admit(offset, buf).map(|moved| {
            let start = usize::try_from(offset).expect("offset fits in usize");
            let state = self.state();
            let available = state.bytes.len().saturating_sub(start).min(moved);
            buf[..available].copy_from_slice(&state.bytes[start..start + available]);
            available
        }))
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> impl Future<Output = io::Result<usize>> + Send {
        std::future::ready(self.admit(offset, buf).inspect(|&moved| {
            let start = usize::try_from(offset).expect("offset fits in usize");
            let mut state = self.state();
            if start + moved > state.bytes.len() {
                state.bytes.resize(start + moved, 0);
            }
            state.bytes[start..start + moved].copy_from_slice(&buf[..moved]);
        }))
    }

    fn sync_all(&self) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    fn sync_data(&self) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(Ok(()))
    }

    fn size(&self) -> impl Future<Output = io::Result<u64>> + Send {
        std::future::ready(Ok(self.state().bytes.len() as u64))
    }

    fn set_len(&self, size: u64) -> impl Future<Output = io::Result<()>> + Send {
        let size = usize::try_from(size).expect("size fits in usize");
        self.state().bytes.resize(size, 0);
        std::future::ready(Ok(()))
    }

    async fn allocate(&self, len: u64) -> io::Result<()> {
        if self.size().await? < len {
            self.set_len(len).await?;
        }
        Ok(())
    }

    fn drop_cache(&self) -> impl Future<Output = io::Result<()>> + Send {
        std::future::ready(Ok(()))
    }
}

/// Stream I/O is not available on a file with direct-I/O constraints; the
/// block layer never reaches for it.
impl AsyncRead for AwkwardFile {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::from(io::ErrorKind::Unsupported)))
    }
}

impl AsyncWrite for AwkwardFile {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::from(io::ErrorKind::Unsupported)))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for AwkwardFile {
    fn poll_seek(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _pos: io::SeekFrom,
    ) -> Poll<io::Result<u64>> {
        Poll::Ready(Err(io::Error::from(io::ErrorKind::Unsupported)))
    }
}

/// The block size every test here uses: a multiple of all three alignments.
const BLOCK: usize = 8192;

/// A block view over an awkward file of `size` bytes, plus a handle on the
/// same file to inspect what it was asked.
fn awkward_blocks(size: usize) -> (AwkwardFile, BlockFile<AwkwardFile>) {
    let file = AwkwardFile::new(size);
    let recorder = file.clone();
    let blocks = BlockFile::new(file, BLOCK).expect("8192 is a multiple of every alignment");
    (recorder, blocks)
}

/// `len` bytes of a pattern whose period (251, a prime) lines up with no
/// alignment, so a misplaced sector cannot compare equal by accident.
fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| u8::try_from(index % 251).expect("modulo fits in u8"))
        .collect()
}

fn assert_every_request_aligned(state: &FakeState) {
    assert!(
        state.requests.iter().all(|request| request.aligned),
        "every request must satisfy all three alignments: {:?}",
        state.requests
    );
}

/// 8192 asked for, 512 returned, and the continuation must still be legal.
///
/// Naively resuming at offset 512 would break the 4 KiB offset alignment; the
/// fake would refuse it and the write would fail. `BlockFile` instead resumes
/// from the boundary below the frontier and rewrites those 512 bytes.
#[tokio::test]
async fn a_short_write_is_completed_without_an_invalid_request() {
    let (recorder, blocks) = awkward_blocks(0);

    let mut page = blocks.buffer(1).expect("buffer allocation");
    page.as_mut_slice().copy_from_slice(&pattern(BLOCK));
    blocks
        .write_blocks(0, page.as_slice())
        .await
        .expect("the short write must be completed, not failed");

    let state = recorder.state();
    assert_every_request_aligned(&state);
    assert_eq!(
        state.requests.len(),
        2,
        "one short transfer, then one that completes it: {:?}",
        state.requests
    );
    assert_eq!(
        state.requests[1].offset, 0,
        "the retry resumes from the aligned boundary below the frontier"
    );
    assert_eq!(state.bytes, page.as_slice(), "every byte must have landed");
}

/// The same for reads, and the bytes must be the file's, not a partially
/// filled buffer.
#[tokio::test]
async fn a_short_read_is_completed_without_an_invalid_request() {
    let expected = pattern(BLOCK);
    let (recorder, blocks) = awkward_blocks(0);
    recorder.state().bytes = expected.clone();

    let mut page = blocks.buffer(1).expect("buffer allocation");
    blocks
        .read_blocks(0, page.as_mut_slice())
        .await
        .expect("the short read must be completed, not failed");

    assert_eq!(page.as_slice(), expected, "every byte must have arrived");
    let state = recorder.state();
    assert_every_request_aligned(&state);
    assert_eq!(state.requests.len(), 2, "{:?}", state.requests);
}

/// The second transfer can be short too, and stop before the first one did:
/// it starts again from the boundary below. That is no error, and the next
/// one completes it, for a write and a read, borrowed and owned.
#[tokio::test]
async fn a_second_short_transfer_that_stops_earlier_is_tried_again() {
    let expected = pattern(BLOCK);
    for owned in [false, true] {
        let (recorder, blocks) = awkward_blocks(0);
        recorder.state().short = VecDeque::from([1100, 864, 512]);
        let mut page = blocks.buffer(1).expect("buffer allocation");
        page.as_mut_slice().copy_from_slice(&expected);
        if owned {
            blocks.write_blocks_aligned(0, page).await.map(drop)
        } else {
            blocks.write_blocks(0, page.as_slice()).await
        }
        .expect("the write goes on");
        assert_eq!(recorder.state().bytes, expected);
        assert_eq!(recorder.state().requests.len(), 4);

        recorder.state().short = VecDeque::from([1100, 864, 512]);
        let mut page = blocks.buffer(1).expect("buffer allocation");
        let read = if owned {
            blocks.read_blocks_aligned(0, page).await
        } else {
            blocks
                .read_blocks(0, page.as_mut_slice())
                .await
                .map(|()| page)
        }
        .expect("the read goes on");
        assert_eq!(read.as_slice(), expected);
        let state = recorder.state();
        assert_eq!(state.requests.len(), 8);
        assert_every_request_aligned(&state);
    }
}

/// A file that never goes further does not keep the loop for ever, and a file
/// that moves nothing is refused at once.
#[tokio::test]
async fn a_transfer_that_never_goes_further_fails() {
    for (stuck_at, write_kind, tries) in [
        (864, io::ErrorKind::InvalidData, 17),
        (0, io::ErrorKind::WriteZero, 2),
    ] {
        let short = || std::iter::once(1100).chain([stuck_at; 50]).collect();
        let (recorder, blocks) = awkward_blocks(BLOCK);
        let mut page = blocks.buffer(1).expect("buffer allocation");
        recorder.state().short = short();
        let write = blocks.write_blocks(0, page.as_slice()).await;
        assert_eq!(write.expect_err("the write stops").kind(), write_kind);
        assert_eq!(recorder.state().requests.len(), tries);

        recorder.state().short = short();
        let read = blocks.read_blocks(0, page.as_mut_slice()).await;
        let kind = read.expect_err("the read stops").kind();
        assert_eq!(kind, io::ErrorKind::InvalidData);
        assert_eq!(recorder.state().requests.len(), 2 * tries);
    }
}

/// A transfer that starts at a later block still resumes on a boundary the
/// file accepts — the frontier is relative to the transfer, the alignment is
/// absolute.
#[tokio::test]
async fn a_short_transfer_mid_file_resumes_on_an_absolute_boundary() {
    let (recorder, blocks) = awkward_blocks(0);
    blocks.grow_to_blocks(4).await.expect("grow failed");

    let mut page = blocks.buffer(2).expect("buffer allocation");
    page.as_mut_slice().fill(0x5C);
    blocks
        .write_blocks(2, page.as_slice())
        .await
        .expect("write failed");

    let state = recorder.state();
    assert_every_request_aligned(&state);
    assert_eq!(
        state.requests[0].offset,
        2 * 8192,
        "the first request starts at the block's own offset"
    );
    assert_eq!(
        state.requests[1].offset,
        2 * 8192,
        "and the retry resumes from the same aligned boundary"
    );
}

/// A memory alignment larger than the block makes a block boundary that the
/// transfer loops cannot resume on, so such a block size is refused up front.
#[test]
fn a_block_smaller_than_the_memory_alignment_is_refused() {
    let file = AwkwardFile::with_constraints(0, IoConstraints::new(512, 512, 4096));
    assert!(
        BlockFile::new(file, 512).is_err_and(|error| error.kind() == io::ErrorKind::InvalidInput),
        "a 512-byte block under a 4096-byte memory alignment must be refused"
    );

    let file = AwkwardFile::with_constraints(0, IoConstraints::new(512, 512, 4096));
    assert!(BlockFile::new(file, 4096).is_ok());
}

/// A caller's own buffer must satisfy the file's memory alignment, and is
/// told so before any request is issued rather than by the device afterwards.
#[tokio::test]
async fn a_misaligned_caller_buffer_is_refused_up_front() {
    let (recorder, blocks) = awkward_blocks(BLOCK);

    // Aligned length, deliberately misaligned address.
    let backing = AlignedBuf::zeroed(8192 + MEMORY_ALIGNMENT, MEMORY_ALIGNMENT);
    let misaligned = &backing.as_slice()[1..8193];
    let error = blocks
        .write_blocks(0, misaligned)
        .await
        .expect_err("a misaligned buffer must be refused");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(
        recorder.state().requests.is_empty(),
        "the file must never see the request"
    );
}

/// Block arithmetic is checked at every conversion. None of these may wrap:
/// a wrapped offset addresses the wrong part of the file, and a wrapped
/// allocation hands back a buffer of the wrong size — both silent in release
/// builds, where the debug-mode overflow panic does not fire.
#[tokio::test]
async fn block_arithmetic_is_checked_at_every_boundary() {
    let (recorder, blocks) = awkward_blocks(BLOCK);

    // An allocation whose byte count overflows `usize`.
    let error = blocks
        .buffer(usize::MAX)
        .expect_err("a buffer that cannot fit in memory must be refused");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

    let mut page = blocks.buffer(1).expect("buffer allocation");

    // A block index whose byte offset overflows `u64`.
    let error = blocks
        .read_blocks(u64::MAX, page.as_mut_slice())
        .await
        .expect_err("an unaddressable block index must be refused");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

    // An index that *does* fit, naming a range whose end does not: the
    // second check, which a single multiplication guard would miss.
    let last = u64::MAX / BLOCK as u64;
    assert!(last.checked_mul(BLOCK as u64).is_some(), "the offset fits");
    let error = blocks
        .read_blocks(last, page.as_mut_slice())
        .await
        .expect_err("a transfer running past the address space must be refused");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    let error = blocks
        .write_blocks(last, page.as_slice())
        .await
        .expect_err("a transfer running past the address space must be refused");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

    // Growing past the address space is refused the same way.
    let error = blocks
        .grow_to_blocks(u64::MAX)
        .await
        .expect_err("an unaddressable length must be refused");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

    assert!(
        recorder.state().requests.is_empty(),
        "no arithmetic failure may reach the file as a request"
    );
}

/// The owned write takes the same path through a short transfer: one owned
/// request (here through the trait's default, the borrowed write), then a
/// borrowed resume from the aligned boundary. The buffer comes back.
#[tokio::test]
async fn a_short_owned_write_is_completed_and_hands_the_buffer_back() {
    let (recorder, blocks) = awkward_blocks(0);

    let mut page = blocks.buffer(1).expect("buffer allocation");
    page.as_mut_slice().copy_from_slice(&pattern(BLOCK));
    let address = page.as_slice().as_ptr();
    let page = blocks
        .write_blocks_durable_aligned(0, page)
        .await
        .expect("the short write must be completed, not failed");

    assert_eq!(
        page.as_slice().as_ptr(),
        address,
        "the same buffer comes back"
    );
    let state = recorder.state();
    assert_every_request_aligned(&state);
    assert_eq!(state.requests.len(), 2, "{:?}", state.requests);
    assert_eq!(state.requests[1].offset, 0, "resumed on the boundary");
    assert_eq!(state.bytes, page.as_slice(), "every byte must have landed");
}

/// The owned read completes a short read the same way, and fills the buffer
/// it hands back.
#[tokio::test]
async fn a_short_owned_read_is_completed() {
    let expected = pattern(2 * BLOCK);
    let (recorder, blocks) = awkward_blocks(0);
    recorder.state().bytes = expected.clone();

    let page = blocks
        .read_blocks_aligned(0, blocks.buffer(2).expect("buffer allocation"))
        .await
        .expect("the short read must be completed, not failed");

    assert_eq!(page.as_slice(), expected, "every byte must have arrived");
    let state = recorder.state();
    assert_every_request_aligned(&state);
    assert_eq!(state.requests.len(), 2, "{:?}", state.requests);
}

/// An owned buffer that misses the file's memory alignment is not refused:
/// the bytes are copied into one that meets it, and the device only ever
/// sees aligned requests.
#[tokio::test]
async fn a_misaligned_owned_buffer_is_realigned() {
    // A small block, because an allocator can put every large buffer on a
    // 512-byte boundary: the one of macOS does.
    let block = MEMORY_ALIGNMENT;
    let recorder = AwkwardFile::with_constraints(0, IoConstraints::uniform(block));
    let blocks = BlockFile::new(recorder.clone(), block).expect("a block is one alignment");

    // Buffers of a little more than a block that live side by side do not all
    // start on a boundary of its size.
    let mut held = Vec::new();
    let mut misaligned = loop {
        let mut buf = AlignedBuf::zeroed(block + 16, 1);
        if !buf.is_aligned_to(MEMORY_ALIGNMENT) {
            buf.truncate(block);
            break buf;
        }
        held.push(buf);
        assert!(held.len() < 64, "every small allocation was 512-aligned");
    };
    misaligned.as_mut_slice().copy_from_slice(&pattern(block));
    let returned = blocks
        .write_blocks_aligned(0, misaligned)
        .await
        .expect("a misaligned owned buffer is realigned, not refused");

    assert!(returned.is_aligned_to(MEMORY_ALIGNMENT));
    assert_eq!(returned.as_slice(), pattern(block));
    let state = recorder.state();
    assert_every_request_aligned(&state);
    assert_eq!(state.bytes, pattern(block), "the copy is what landed");
}
