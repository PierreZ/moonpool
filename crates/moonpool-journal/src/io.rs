//! Block I/O over owned, aligned buffers, and block reads that treat a
//! failing medium as damaged bytes, CLSTORE's treatment of EIO: the block is
//! read again, in the end on its own (a passing transport error clears there),
//! and if the medium still fails it, it is zero-filled. An entry or a metainfo
//! copy there then fails its checksum and goes down the one detection path.
//! A hint record there would read as never written, which a crash can leave
//! too, so [`read_bytes`] also says which bytes were unreadable, and the
//! open scan never takes them for an end a crash left.
//!
//! Every write and read here moves an [`AlignedBuf`] through
//! [`BlockFile`]'s zero-copy methods: the journal encodes a batch, a header
//! or the metainfo straight into the buffer the kernel transfers, and a
//! direct-I/O segment never copies it on the way.

use std::io;
use std::ops::{Deref, Range};

use moonpool_core::{AlignedBuf, BlockFile, LocalStorageFile};

use crate::format::{BLOCK, BLOCK_U64, align_up, u64_of, usize_of};

/// A zeroed buffer of `len` bytes for the journal to encode into, on a
/// block boundary.
///
/// A block boundary meets the memory alignment of every direct-I/O file the
/// journal opens in practice (a device's is at most its logical block, and
/// a journal block is 4 KiB). A file that demanded more would still be
/// served: [`BlockFile`] copies a buffer that misses its alignment once into
/// one that meets it.
pub(crate) fn block_buf(len: usize) -> AlignedBuf {
    AlignedBuf::zeroed(len, BLOCK)
}

/// Make what `file` reads be what its device holds: sync it, then drop its
/// clean cached pages.
///
/// A failed writeback (fsyncgate) leaves pages that the kernel marked clean
/// although the device never got them. No later sync writes them, and reads
/// go on returning them, in the next process too, since a restart keeps the
/// page cache. Opening reads every file through this first, so a batch or a
/// metainfo copy whose commit failed reads as what a power loss leaves, not
/// as written. The sync comes first because a dirty page is never dropped:
/// a predecessor's unsynced write reaches the device, and is then read back
/// from it. A direct-I/O file has no cache to drop.
pub(crate) async fn read_from_device<F: LocalStorageFile>(file: &BlockFile<F>) -> io::Result<()> {
    file.sync_data().await?;
    file.get_ref().drop_cache().await
}

/// The byte that fills blocks which hold no data (the reserve, the space
/// between the two metainfo copies), so that a scrub can check them. Not
/// zero: a write that the device lost reads as zeros, and must not pass for
/// whole.
const FILLER: u8 = 0xA5;

/// Fill `buf` with the filler.
pub(crate) fn fill(buf: &mut [u8]) {
    buf.fill(FILLER);
}

/// Whether `len` bytes from byte `at` of `file` read as the filler.
pub(crate) async fn is_filled<F: LocalStorageFile>(
    file: &BlockFile<F>,
    at: u64,
    len: usize,
) -> io::Result<bool> {
    is_all(file, at, len, FILLER).await
}

/// Whether `len` bytes from byte `at` of `file` all read, as `value`. A block
/// that the medium does not read is no such block, also for a `value` of zero.
pub(crate) async fn is_all<F: LocalStorageFile>(
    file: &BlockFile<F>,
    at: u64,
    len: usize,
    value: u8,
) -> io::Result<bool> {
    let held = read_bytes(file, at, len).await?;
    Ok(held.unreadable().is_empty() && held.iter().all(|byte| *byte == value))
}

/// Write the filler over `len` bytes from block `first_block`, durable on
/// return.
pub(crate) async fn write_filler<F: LocalStorageFile>(
    file: &BlockFile<F>,
    first_block: u64,
    len: usize,
) -> io::Result<()> {
    let mut filler = block_buf(len);
    fill(filler.as_mut_slice());
    write_blocks_durable(file, first_block, filler).await?;
    Ok(())
}

/// The `EIO` code (Linux and macOS): the device failed the transfer.
const EIO: i32 = 5;

/// Whether a read error is the medium failing: `EIO` only. Every other
/// error (an interrupted or timed-out read, no memory, a shutdown, a bad
/// request) says nothing about the bytes on the disk, so it fails the read
/// instead of counting the blocks as damaged.
fn is_media_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(EIO)
}

/// Read whole blocks from `first_block` into `buf`, zero-filling every block
/// the medium fails to read. Returns the filled buffer and the indexes (from
/// `first_block`) of the blocks the medium failed to read twice.
///
/// A read that fails is made again in halves, down to one block: a disk of one
/// hundred operations each second needs seconds for a call for each block. So
/// one bad block of `n` costs about `2 * log2(n)` calls and not `n`, and `n` bad
/// ones cost `2 * n` at most.
async fn read_blocks<F: LocalStorageFile>(
    file: &BlockFile<F>,
    first_block: u64,
    buf: AlignedBuf,
) -> io::Result<(AlignedBuf, Vec<usize>)> {
    let len = buf.len();
    match file.read_blocks_aligned(first_block, buf).await {
        Ok(buf) => return Ok((buf, Vec::new())),
        Err(error) if !is_media_error(&error) && !is_end(&error) => return Err(error),
        Err(_) => {}
    }
    // The failed read took the buffer: the retry, the rare path, reads into a
    // new one.
    let blocks = len / BLOCK;
    let mut buf = file.buffer(blocks)?;
    let mut unreadable = Vec::new();
    // The parts still to read, the first one last.
    let mut parts = halves(0..blocks);
    while let Some(part) = parts.pop() {
        let block = first_block + u64_of(part.start);
        let chunk = &mut buf.as_mut_slice()[part.start * BLOCK..part.end * BLOCK];
        let read = match file.read_blocks(block, chunk).await {
            Err(error) if is_end(&error) && part.len() == 1 => {
                read_to_end(file, block, chunk).await
            }
            read => read,
        };
        match read {
            Ok(()) => {}
            Err(error) if !is_media_error(&error) && !is_end(&error) => return Err(error),
            Err(_) if part.len() > 1 => parts.extend(halves(part)),
            Err(_) => {
                chunk.fill(0);
                unreadable.push(part.start);
            }
        }
    }
    Ok((buf, unreadable))
}

/// The two halves of `part`, the second one first. A part of one block stays
/// whole.
fn halves(part: Range<usize>) -> Vec<Range<usize>> {
    let middle = part.start + part.len() / 2;
    let halves = [middle..part.end, part.start..middle];
    halves.into_iter().filter(|half| !half.is_empty()).collect()
}

/// Whether a read error is the file ending inside the blocks asked for.
fn is_end(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::UnexpectedEof
}

/// Read block `block` of a file that ends inside it, or before it: the
/// bytes up to the end, then zeros, as if the file went on in zeros.
async fn read_to_end<F: LocalStorageFile>(
    file: &BlockFile<F>,
    block: u64,
    chunk: &mut [u8],
) -> io::Result<()> {
    let start = block * BLOCK_U64;
    // Stop at the file's end rather than at a read of zero bytes: under
    // direct I/O a second read from the unaligned end would fail.
    let size = file.get_ref().size().await?;
    let end = usize::try_from(size.saturating_sub(start))
        .unwrap_or(usize::MAX)
        .min(chunk.len());
    let mut filled = 0;
    while filled < end {
        let read = file
            .get_ref()
            .read_at(start + u64_of(filled), &mut chunk[filled..end])
            .await?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    chunk[filled..].fill(0);
    Ok(())
}

/// The blocks of `file` a read reaches, a partial last block counted.
///
/// The journal writes whole blocks, but a crash in an unsynced growth can
/// leave a file that ends inside one: the file system kept the growth up
/// to a sector (the simulator's "unsynced growth survived in part"). The
/// sectors before that end hold what was written, a hint record of the
/// last batch among them, so the open reads them, and zeros past the end,
/// rather than dropping the block.
pub(crate) async fn blocks_held<F: LocalStorageFile>(file: &BlockFile<F>) -> io::Result<u64> {
    Ok(file.get_ref().size().await?.div_ceil(BLOCK_U64))
}

/// Bytes read through whole blocks: the blocks' buffer and the range of it
/// that was asked for, read in place rather than copied out.
pub(crate) struct ReadBytes {
    buf: AlignedBuf,
    skip: usize,
    len: usize,
    /// The byte ranges, in the bytes asked for, that the medium failed to
    /// read: they read as zeros.
    unreadable: Vec<Range<usize>>,
}

impl ReadBytes {
    /// The byte ranges, in the bytes asked for, that the medium failed to
    /// read. Zeros there are not bytes the disk holds: a hint record there
    /// is not "never written", which a crash could explain.
    pub(crate) fn unreadable(&self) -> &[Range<usize>] {
        &self.unreadable
    }

    /// Whether `range` of the bytes asked for reads as zeros that the disk
    /// holds: a byte that the medium failed to read is not one.
    pub(crate) fn reads_zeros(&self, range: Range<usize>) -> bool {
        let failed = |bad: &Range<usize>| bad.start < range.end && range.start < bad.end;
        !self.unreadable.iter().any(failed) && self[range].iter().all(|byte| *byte == 0)
    }
}

impl Deref for ReadBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf.as_slice()[self.skip..self.skip + self.len]
    }
}

/// Read `len` bytes at `offset` through whole blocks.
pub(crate) async fn read_bytes<F: LocalStorageFile>(
    file: &BlockFile<F>,
    offset: u64,
    len: usize,
) -> io::Result<ReadBytes> {
    if len == 0 {
        return Ok(ReadBytes {
            buf: AlignedBuf::default(),
            skip: 0,
            len: 0,
            unreadable: Vec::new(),
        });
    }
    let start = offset / BLOCK_U64 * BLOCK_U64;
    let end = align_up(offset + u64_of(len), BLOCK_U64);
    let buf = file.buffer(usize_of((end - start) / BLOCK_U64))?;
    let (buf, failed) = read_blocks(file, start / BLOCK_U64, buf).await?;
    let skip = usize_of(offset - start);
    let unreadable = failed
        .into_iter()
        .map(|block| (block * BLOCK).saturating_sub(skip)..((block + 1) * BLOCK - skip).min(len))
        .filter(|range| !range.is_empty())
        .collect();
    Ok(ReadBytes {
        buf,
        skip,
        len,
        unreadable,
    })
}

/// Read `len` bytes at `offset` and decode them. Bytes that do not decode are
/// read once more before the verdict: a read can come back wrong (from
/// another place, or through a bad cable) over a disk that is whole. Bytes
/// the medium failed to read were read twice already.
pub(crate) async fn read_decoded<F: LocalStorageFile, T>(
    file: &BlockFile<F>,
    offset: u64,
    len: usize,
    decode: impl Fn(&[u8]) -> Option<T>,
) -> io::Result<(ReadBytes, Option<T>)> {
    let bytes = read_bytes(file, offset, len).await?;
    let decoded = decode(&bytes);
    if decoded.is_some() || !bytes.unreadable().is_empty() {
        return Ok((bytes, decoded));
    }
    let bytes = read_bytes(file, offset, len).await?;
    let decoded = decode(&bytes);
    Ok((bytes, decoded))
}

/// Write `buf` (a whole number of blocks) at block `first_block`, with no
/// copy. Returns the buffer.
pub(crate) async fn write_blocks<F: LocalStorageFile>(
    file: &BlockFile<F>,
    first_block: u64,
    buf: AlignedBuf,
) -> io::Result<AlignedBuf> {
    assert!(buf.len().is_multiple_of(BLOCK), "writes are whole blocks");
    if buf.is_empty() {
        return Ok(buf);
    }
    file.write_blocks_aligned(first_block, buf).await
}

/// Write `buf` (a whole number of blocks) at block `first_block`, durable
/// on return: [`BlockFile::write_blocks_durable_aligned`]. Only these
/// blocks; a caller with another unsynced write in the file syncs it first.
pub(crate) async fn write_blocks_durable<F: LocalStorageFile>(
    file: &BlockFile<F>,
    first_block: u64,
    buf: AlignedBuf,
) -> io::Result<AlignedBuf> {
    assert!(buf.len().is_multiple_of(BLOCK), "writes are whole blocks");
    if buf.is_empty() {
        return Ok(buf);
    }
    file.write_blocks_durable_aligned(first_block, buf).await
}

/// Whether a write or an allocation failed because the disk is full. None
/// of its bytes can be counted on, and the disk itself is healthy.
pub(crate) fn is_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::StorageFull
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{EIO, is_media_error};

    #[test]
    fn only_eio_counts_as_media_damage() {
        assert!(is_media_error(&io::Error::from_raw_os_error(EIO)));
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::TimedOut,
            io::ErrorKind::OutOfMemory,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::Other,
        ] {
            assert!(!is_media_error(&io::Error::from(kind)), "{kind:?}");
        }
    }
}
