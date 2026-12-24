//! [`BlockFile`]: a thin block-addressed view of one already-open file.
//!
//! ```text
//! database / journal / pager
//!             │
//!             ▼
//!       BlockFile<F>
//!             │
//!             ▼
//!        StorageFile
//!         ╱        ╲
//!    simulated    real
//!   file backend  file backend
//! ```
//!
//! Storage engines address their data in fixed-size blocks: page 7, block 512.
//! Translating that to byte offsets, and turning the partial transfers a file
//! is allowed to return into the whole-block transfers an engine needs, is
//! bookkeeping every such engine would otherwise repeat. That bookkeeping —
//! and nothing else — is what this type is.
//!
//! # What it is not
//!
//! `BlockFile` wraps exactly **one already-open file**, and it never touches
//! the filesystem namespace. It takes no path, stores no path, and cannot
//! open, create, rename, or delete anything: the caller opens the file and
//! hands it over.
//!
//! ```rust
//! use moonpool_core::{BlockFile, OpenOptions, StorageProvider, TokioStorageProvider};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> std::io::Result<()> {
//! # let dir = tempfile::tempdir()?;
//! # let path = dir.path().join("data");
//! # let path = path.to_str().ok_or_else(|| std::io::Error::other("path is not UTF-8"))?;
//! let provider = TokioStorageProvider::new();
//! // The caller opens the file; BlockFile only counts it in blocks.
//! let file = provider.open(path, OpenOptions::create_write().read(true)).await?;
//! let blocks = BlockFile::new(file, 4096)?;
//!
//! let mut page = blocks.buffer(1)?;
//! page.as_mut_slice().fill(7);
//! blocks.write_blocks(3, page.as_slice()).await?; // visible
//! blocks.sync().await?; // durable
//!
//! let mut read_back = blocks.buffer(1)?;
//! blocks.read_blocks(3, read_back.as_mut_slice()).await?;
//! assert_eq!(read_back.as_slice(), page.as_slice());
//! # Ok(())
//! # }
//! ```
//!
//! There is deliberately no `BlockFile::open`, no `BlockProvider`, and no
//! block-level equivalent of `sync_dir`: an operation that needs a path is an
//! operation for [`StorageProvider`](crate::StorageProvider). Nor does a
//! `BlockFile` represent a directory, several files, a region table, a
//! manifest, a namespace, or a virtual disk. It is one file, counted in
//! blocks.
//!
//! # What a block is not
//!
//! The block size is the *caller's* unit and nothing else:
//!
//! - it is **not** the file's I/O alignment ([`IoConstraints`]), though it
//!   must be a multiple of it — a 16 KiB page on a device that transfers in
//!   512-byte units is perfectly ordinary;
//! - it is **not** a crash-atomicity unit. Nothing here makes a block-sized
//!   write atomic, and the simulator will happily tear one;
//! - it is **not** durability. `write_blocks` returns when the bytes are
//!   visible; only [`sync`](BlockFile::sync) makes them durable.

use std::io;

#[cfg(doc)]
use crate::StorageFile;
use crate::storage::invalid_input;
use crate::{AlignedBuf, IoConstraints, LocalStorageFile};

/// How many transfers in a row may bring nothing new before a transfer fails.
///
/// A transfer resumes on an alignment boundary, so a short one can stop before
/// the first byte that is still missing. A real or simulated disk goes further
/// at one of the next tries. A file that never does would keep the loop here
/// for ever.
const MAX_STALLED: usize = 16;

/// A block-addressed view of one open file.
///
/// `F` is the file this borrows its bytes, durability, and alignment from:
/// any [`LocalStorageFile`], so every [`StorageFile`] and a thread-per-core
/// backend's file alike. Its futures are `Send` exactly when the file's are.
/// `BlockFile` adds block arithmetic and whole-transfer loops on top and
/// holds no state of its own beyond the block size.
///
/// It never touches the filesystem namespace: it takes no path and cannot
/// open, create, rename or delete a file. The block size is the caller's
/// unit only. It is not the file's I/O alignment (though it must be a
/// multiple of it), not a crash-atomicity unit, and not durability:
/// [`write_blocks`](Self::write_blocks) makes bytes visible, and only
/// [`sync`](Self::sync) makes them durable.
#[derive(Debug)]
pub struct BlockFile<F> {
    file: F,
    block_size: usize,
    /// The granularity at which a transfer may be resumed: the coarsest of the
    /// file's three alignments, and `1` on an unconstrained file. See
    /// [`BlockFile::read_blocks`] for why resuming anywhere else is invalid.
    transfer_step: usize,
}

impl<F: LocalStorageFile> BlockFile<F> {
    /// Wrap an already-open file, addressing it in `block_size`-byte blocks.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `block_size` is zero, or if
    /// it does not satisfy the file's I/O constraints — a block that cannot be
    /// transferred in one call is not a block size the file can honour. On a
    /// buffered file any positive size is accepted.
    pub fn new(file: F, block_size: usize) -> io::Result<Self> {
        if block_size == 0 {
            return Err(invalid_input("block size must be greater than zero"));
        }
        let constraints = file.constraints();
        if !block_size.is_multiple_of(constraints.length_alignment()) {
            return Err(invalid_input(format!(
                "block size {block_size} is not a multiple of the file's length alignment {}",
                constraints.length_alignment()
            )));
        }
        let offset_alignment = constraints.offset_alignment();
        if !(block_size as u64).is_multiple_of(offset_alignment) {
            return Err(invalid_input(format!(
                "block size {block_size} is not a multiple of the file's offset alignment \
                 {offset_alignment}, so block boundaries would be unaddressable"
            )));
        }
        let memory_alignment = constraints.memory_alignment();
        if !block_size.is_multiple_of(memory_alignment) {
            return Err(invalid_input(format!(
                "block size {block_size} is not a multiple of the file's memory alignment \
                 {memory_alignment}, so a short transfer could not resume on a block boundary"
            )));
        }
        // All three alignments are powers of two, so the coarsest of them is
        // their least common multiple: a boundary that satisfies all three at
        // once. `block_size` is a multiple of each (checked above), so it is a
        // multiple of the step, and every request the transfer loops issue
        // starts on a step boundary inside a block-aligned range.
        let offset_alignment = usize::try_from(constraints.offset_alignment())
            .map_err(|_| invalid_input("the file's offset alignment does not fit in memory"))?;
        let transfer_step = offset_alignment
            .max(constraints.length_alignment())
            .max(memory_alignment);
        Ok(Self {
            file,
            block_size,
            transfer_step,
        })
    }

    /// The block size this view was built with.
    #[must_use]
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    /// The alignment the underlying file requires, unchanged.
    ///
    /// Reported so a caller can allocate buffers this file will accept without
    /// reaching past the block layer; see [`buffer`](Self::buffer).
    #[must_use]
    pub fn constraints(&self) -> IoConstraints {
        self.file.constraints()
    }

    /// The file underneath, for the operations that are not block-shaped.
    #[must_use]
    pub fn get_ref(&self) -> &F {
        &self.file
    }

    /// Unwrap the file, discarding the block view.
    #[must_use]
    pub fn into_inner(self) -> F {
        self.file
    }

    /// Allocate a zeroed buffer of `blocks` blocks that satisfies the file's
    /// memory alignment.
    ///
    /// Reuses [`AlignedBuf`] rather than growing a second aligned allocator:
    /// direct I/O needs an aligned buffer, and this is where a block-shaped
    /// caller gets one.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] if `blocks` blocks do not fit in
    /// memory. Returning that beats wrapping to a small allocation, which
    /// would hand back a buffer of the wrong size in release builds.
    pub fn buffer(&self, blocks: usize) -> io::Result<AlignedBuf> {
        let bytes = blocks.checked_mul(self.block_size).ok_or_else(|| {
            invalid_input(format!(
                "{blocks} blocks of {} bytes do not fit in memory",
                self.block_size
            ))
        })?;
        Ok(AlignedBuf::for_constraints(bytes, self.constraints()))
    }

    /// Read whole blocks starting at `block_index` into `buf`.
    ///
    /// `buf.len()` must be a non-zero multiple of the block size, and `buf`
    /// must satisfy the file's memory alignment — [`buffer`](Self::buffer)
    /// returns one that does. Unlike [`StorageFile::read_at`], this fills the
    /// buffer completely or fails: short reads are looped over, and a range
    /// that runs past the end of the file is
    /// [`io::ErrorKind::UnexpectedEof`]. Handling partial transfers is exactly
    /// the job this layer exists to do.
    ///
    /// # Resuming a short read
    ///
    /// Every request this issues is valid for the file's constraints, however
    /// the previous one stopped. A short read may end anywhere the file's
    /// contract allows — not necessarily on an alignment boundary — so
    /// resuming at `offset + moved` could ask for a misaligned offset, a
    /// misaligned length, or a misaligned buffer address, all of which a
    /// direct-I/O file is entitled to refuse. Instead the next request starts
    /// at the alignment boundary at or below the frontier and re-reads the few
    /// bytes in between. On an unconstrained file that boundary *is* the
    /// frontier, so nothing is ever read twice.
    ///
    /// That request may be short too, and stop before the frontier. It is
    /// issued again: a short transfer is no error, and the next one can go
    /// further. Only a file that does this many times in a row is refused.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for a buffer that is not a whole number
    /// of blocks or does not meet the file's memory alignment,
    /// [`io::ErrorKind::UnexpectedEof`] if the file ends inside the range,
    /// [`io::ErrorKind::InvalidData`] if many transfers in a row stop before
    /// the first byte that is still missing, and any error the file itself
    /// reports.
    pub async fn read_blocks(&self, block_index: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = self.range(block_index, buf.len())?;
        self.check_buffer(buf)?;
        self.read_from(block_index, start, buf, 0).await
    }

    /// [`read_blocks`](Self::read_blocks) into an owned buffer, through
    /// [`StorageFile::read_at_aligned`]: the zero-copy read. Returns the
    /// filled buffer.
    ///
    /// The same transfer and the same errors, with two differences. A buffer
    /// that misses the file's memory alignment is not refused: it is replaced
    /// by one that meets it, which is the buffer returned. And only the first
    /// request moves the buffer; the rare short read is resumed through the
    /// borrowed [`read_at`](StorageFile::read_at), so its tail may be copied.
    /// On error the buffer is dropped.
    ///
    /// # Errors
    ///
    /// As [`read_blocks`](Self::read_blocks), less the misaligned buffer.
    pub async fn read_blocks_aligned(
        &self,
        block_index: u64,
        buf: AlignedBuf,
    ) -> io::Result<AlignedBuf> {
        let start = self.range(block_index, buf.len())?;
        let buf = self.realign(buf, false);
        let len = buf.len();
        let (moved, mut buf) = self.file.read_at_aligned(start, buf).await?;
        if moved == 0 {
            return Err(self.stalled_read_error(block_index, 0, len).await);
        }
        if moved < len {
            self.read_from(block_index, start, buf.as_mut_slice(), moved)
                .await?;
        }
        Ok(buf)
    }

    /// The read loop: fill `buf` (the range at byte `start`) from `done` on.
    async fn read_from(
        &self,
        block_index: u64,
        start: u64,
        buf: &mut [u8],
        mut done: usize,
    ) -> io::Result<()> {
        let len = buf.len();
        let mut stalled = 0;
        while done < len {
            // Resume from the step boundary at or below the frontier, not from
            // the frontier itself. A short transfer may stop anywhere the
            // file's own contract allows, and continuing from there would ask
            // for a misaligned offset, a misaligned length, or a misaligned
            // buffer address — a request the file is entitled to refuse. The
            // bytes between the boundary and the frontier are simply read
            // again.
            let from = self.align_down(done);
            let moved = self
                .file
                .read_at(start + from as u64, &mut buf[from..])
                .await?;
            let reached = from + moved;
            if reached > done {
                done = reached;
                stalled = 0;
                continue;
            }
            // The read brought nothing new: either the file ends inside the
            // range, or this transfer stopped short of the frontier. Only the
            // length of the file tells the two apart, and this is a rare path,
            // so the extra query is free.
            stalled += 1;
            let error = self.stalled_read_error(block_index, done, len).await;
            if moved == 0 || stalled == MAX_STALLED || error.kind() != io::ErrorKind::InvalidData {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Write whole blocks starting at `block_index`.
    ///
    /// `buf.len()` must be a non-zero multiple of the block size, and `buf`
    /// must satisfy the file's memory alignment. Short writes are looped over
    /// the same way [`read_blocks`](Self::read_blocks) loops over short reads
    /// — resuming on an alignment boundary and rewriting the bytes in between,
    /// which is safe because they are the same bytes from the same buffer — so
    /// on `Ok` every byte has been written. Writing past the end of the file
    /// extends it.
    ///
    /// Completion means the bytes are *visible*, not durable: only a following
    /// [`sync`](Self::sync) makes them survive a crash, whether or not the
    /// file was opened for direct I/O.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for a buffer that is not a whole number
    /// of blocks or does not meet the file's memory alignment,
    /// [`io::ErrorKind::WriteZero`] if the file stops accepting bytes,
    /// [`io::ErrorKind::InvalidData`] if many transfers in a row stop before
    /// the first byte that is still missing, and any error the file itself
    /// reports.
    pub async fn write_blocks(&self, block_index: u64, buf: &[u8]) -> io::Result<()> {
        self.transfer_blocks(block_index, buf, false).await
    }

    /// Write whole blocks starting at `block_index`, each piece through
    /// [`StorageFile::write_at_durable`]: on `Ok` every byte of `buf` is
    /// durable.
    ///
    /// The same transfer as [`write_blocks`](Self::write_blocks), short writes
    /// looped the same way; every piece is durable when its call returns, so
    /// the whole range is once the loop ends. Only `buf`'s range: an earlier
    /// write elsewhere in the file that no sync has covered stays volatile
    /// (see [`StorageFile::write_at_durable`]).
    ///
    /// # Errors
    ///
    /// As [`write_blocks`](Self::write_blocks). An error leaves the range's
    /// durability unknown.
    pub async fn write_blocks_durable(&self, block_index: u64, buf: &[u8]) -> io::Result<()> {
        self.transfer_blocks(block_index, buf, true).await
    }

    /// [`write_blocks`](Self::write_blocks) from an owned buffer, through
    /// [`StorageFile::write_at_aligned`]: the zero-copy write. Returns the
    /// buffer, for the caller to reuse.
    ///
    /// The same transfer and the same errors, with the differences of
    /// [`read_blocks_aligned`](Self::read_blocks_aligned): a buffer that
    /// misses the file's memory alignment is copied once into one that meets
    /// it (and that one is returned), and a short write is resumed through
    /// the borrowed [`write_at`](StorageFile::write_at). On error the buffer
    /// is dropped.
    ///
    /// # Errors
    ///
    /// As [`write_blocks`](Self::write_blocks), less the misaligned buffer.
    pub async fn write_blocks_aligned(
        &self,
        block_index: u64,
        buf: AlignedBuf,
    ) -> io::Result<AlignedBuf> {
        self.transfer_blocks_owned(block_index, buf, false).await
    }

    /// [`write_blocks_durable`](Self::write_blocks_durable) from an owned
    /// buffer, through [`StorageFile::write_at_durable_aligned`]: the
    /// zero-copy durable write, with the differences of
    /// [`write_blocks_aligned`](Self::write_blocks_aligned). On `Ok` every
    /// byte of the buffer is durable.
    ///
    /// # Errors
    ///
    /// As [`write_blocks_durable`](Self::write_blocks_durable), less the
    /// misaligned buffer.
    pub async fn write_blocks_durable_aligned(
        &self,
        block_index: u64,
        buf: AlignedBuf,
    ) -> io::Result<AlignedBuf> {
        self.transfer_blocks_owned(block_index, buf, true).await
    }

    /// The write loop behind [`write_blocks`](Self::write_blocks) and
    /// [`write_blocks_durable`](Self::write_blocks_durable).
    async fn transfer_blocks(&self, block_index: u64, buf: &[u8], durable: bool) -> io::Result<()> {
        let start = self.range(block_index, buf.len())?;
        self.check_buffer(buf)?;
        self.transfer_from(block_index, start, buf, 0, durable)
            .await
    }

    /// The owned write behind [`write_blocks_aligned`](Self::write_blocks_aligned)
    /// and [`write_blocks_durable_aligned`](Self::write_blocks_durable_aligned):
    /// one owned request, then the borrowed loop for whatever it left.
    async fn transfer_blocks_owned(
        &self,
        block_index: u64,
        buf: AlignedBuf,
        durable: bool,
    ) -> io::Result<AlignedBuf> {
        let start = self.range(block_index, buf.len())?;
        let buf = self.realign(buf, true);
        let len = buf.len();
        let (moved, buf) = if durable {
            self.file.write_at_durable_aligned(start, buf).await?
        } else {
            self.file.write_at_aligned(start, buf).await?
        };
        if moved == 0 {
            return Err(write_zero(block_index, 0, len));
        }
        if moved < len {
            self.transfer_from(block_index, start, buf.as_slice(), moved, durable)
                .await?;
        }
        Ok(buf)
    }

    /// The write loop: write `buf` (the range at byte `start`) from `done`
    /// on.
    async fn transfer_from(
        &self,
        block_index: u64,
        start: u64,
        buf: &[u8],
        mut done: usize,
        durable: bool,
    ) -> io::Result<()> {
        let len = buf.len();
        let mut stalled = 0;
        while done < len {
            // As in `read_blocks`: resume on a step boundary, rewriting the
            // bytes between it and the frontier. Rewriting them is safe — they
            // are the same bytes from the same buffer.
            let from = self.align_down(done);
            let at = start + from as u64;
            let moved = if durable {
                self.file.write_at_durable(at, &buf[from..]).await?
            } else {
                self.file.write_at(at, &buf[from..]).await?
            };
            if moved == 0 {
                return Err(write_zero(block_index, done, len));
            }
            let reached = from + moved;
            if reached > done {
                done = reached;
                stalled = 0;
                continue;
            }
            // It stopped before the frontier. The next one can go further.
            stalled += 1;
            if stalled == MAX_STALLED {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{stalled} short writes in a row left a {len}-byte transfer at block \
                         {block_index} at {done} bytes, which the file's {}-byte alignment \
                         cannot resume past",
                        self.transfer_step
                    ),
                ));
            }
        }
        Ok(())
    }

    /// `buf`, or — when it misses the file's memory alignment — a buffer of
    /// the same length that meets it, holding a copy of `buf`'s bytes when
    /// `keep` asks for them (a write) and zeros otherwise (a read).
    fn realign(&self, buf: AlignedBuf, keep: bool) -> AlignedBuf {
        let constraints = self.constraints();
        if buf.is_aligned_to(constraints.memory_alignment()) {
            return buf;
        }
        // The length is a whole number of blocks (`range` checked it), and a
        // block is a multiple of the length alignment, so this cannot panic.
        let mut aligned = AlignedBuf::for_constraints(buf.len(), constraints);
        if keep {
            aligned.as_mut_slice().copy_from_slice(buf.as_slice());
        }
        aligned
    }

    /// Make every completed write durable, data and length alike.
    ///
    /// # Errors
    ///
    /// Any error the file's sync reports.
    pub async fn sync(&self) -> io::Result<()> {
        self.file.sync_all().await
    }

    /// Make completed writes durable without waiting for metadata.
    ///
    /// # Errors
    ///
    /// Any error the file's sync reports.
    pub async fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data().await
    }

    /// The file's size in whole blocks, rounding a partial trailing block
    /// down: a block that is not all there is not a block this view can read.
    ///
    /// # Errors
    ///
    /// Any error the file's size query reports.
    pub async fn size_in_blocks(&self) -> io::Result<u64> {
        Ok(self.file.size().await? / self.block_size as u64)
    }

    /// Grow the file to at least `blocks` blocks, leaving a larger file alone.
    ///
    /// This makes the range addressable; it does not allocate physical
    /// storage, initialize the new bytes, or make the new length durable —
    /// three separate things, none of which this is. The new blocks read
    /// whatever the file's backend leaves there, which the simulator makes a
    /// point of varying.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] if the requested size overflows, and
    /// any error the file's size query or resize reports.
    pub async fn grow_to_blocks(&self, blocks: u64) -> io::Result<()> {
        let wanted = blocks
            .checked_mul(self.block_size as u64)
            .ok_or_else(|| invalid_input("file size overflows u64"))?;
        if self.file.size().await? >= wanted {
            return Ok(());
        }
        self.file.set_len(wanted).await
    }

    /// Round a byte count down to a boundary every one of the file's three
    /// alignments accepts. The identity on an unconstrained file.
    fn align_down(&self, offset: usize) -> usize {
        offset & !(self.transfer_step - 1)
    }

    /// Classify a read that stopped making progress.
    ///
    /// A file that simply ends inside the requested range is the ordinary
    /// case, and reports [`io::ErrorKind::UnexpectedEof`] exactly as a
    /// zero-length read does. A file long enough to satisfy the range that
    /// did not advance moved a transfer that stopped before the frontier: that
    /// is [`io::ErrorKind::InvalidData`], for the caller to try again or, after
    /// [`MAX_STALLED`] of them, to give up.
    async fn stalled_read_error(&self, block_index: u64, done: usize, len: usize) -> io::Error {
        let start = block_index.saturating_mul(self.block_size as u64);
        let end = start.saturating_add(len as u64);
        match self.file.size().await {
            Ok(size) if size >= end => io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "a short read left a {len}-byte transfer at block {block_index} stuck at \
                     {done} bytes, which the file's {}-byte alignment cannot resume past",
                    self.transfer_step
                ),
            ),
            _ => io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("file ended {done} bytes into a {len}-byte read at block {block_index}"),
            ),
        }
    }

    /// Check the caller's buffer against the file's constraints, before the
    /// first request rather than inside it.
    ///
    /// The length is already known to be a whole number of blocks, and a block
    /// is a multiple of the length alignment; what remains is the buffer's
    /// address. [`BlockFile::buffer`] returns one that satisfies it.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] naming the alignment the buffer misses.
    fn check_buffer(&self, buf: &[u8]) -> io::Result<()> {
        let memory_alignment = self.constraints().memory_alignment();
        if (buf.as_ptr() as usize).is_multiple_of(memory_alignment) {
            return Ok(());
        }
        Err(invalid_input(format!(
            "this file requires {memory_alignment}-byte aligned buffers; \
             use BlockFile::buffer to allocate one"
        )))
    }

    /// Byte offset of a block-aligned transfer, validating its length and
    /// that the whole range is addressable.
    ///
    /// Both ends are checked: a block index can overflow a byte offset on its
    /// own, and an index that fits can still name a range whose *end* does
    /// not. Neither may wrap — a wrapped offset addresses the wrong part of
    /// the file rather than failing.
    fn range(&self, block_index: u64, len: usize) -> io::Result<u64> {
        if len == 0 || !len.is_multiple_of(self.block_size) {
            return Err(invalid_input(format!(
                "transfer of {len} bytes is not a non-zero multiple of the {}-byte block size",
                self.block_size
            )));
        }
        let start = block_index
            .checked_mul(self.block_size as u64)
            .ok_or_else(|| {
                invalid_input(format!("block index {block_index} overflows a byte offset"))
            })?;
        start.checked_add(len as u64).ok_or_else(|| {
            invalid_input(format!(
                "a {len}-byte transfer at block {block_index} runs past the end of the address \
                 space"
            ))
        })?;
        Ok(start)
    }
}

/// The error for a write the file stopped accepting bytes for.
fn write_zero(block_index: u64, done: usize, len: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::WriteZero,
        format!("file accepted only {done} of {len} bytes at block {block_index}"),
    )
}
