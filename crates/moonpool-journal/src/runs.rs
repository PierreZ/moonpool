//! Entries read in runs: one read for many entries that sit close together
//! in a data file, then each entry checked in memory.
//!
//! A read of one entry goes through whole blocks, so reading the 1,024
//! small entries of one batch one by one reads the same few blocks again
//! and again. FASTER scans its log by pages, not by records
//! (`cc/src/core/log_scan.h`), and bitcask folds a file in chunks of 64 KiB
//! that grow to fit a large entry (`bitcask_fileops:fold_file_loop/8`).
//! Here the caller already knows which entries it wants and where each one
//! is (from the keydir or the hint records), so a run covers only those
//! entries: a gap of more than one block between two of them, or a run
//! that would pass [`RUN_BYTES`], starts a new run. An entry larger than
//! [`RUN_BYTES`] is a run alone.
//!
//! The checks are the ones a read of one entry makes, on the same bytes: the
//! header decodes under its CRC, it names the identity and header CRC that
//! the caller expects, and the payload matches the payload CRC. A block the
//! medium fails to read is zero-filled ([`read_bytes`]), so only the entries
//! that touch it fail their checks.

use std::ops::Range;

use moonpool_core::{BlockFile, LocalStorageFile};

use crate::format::{
    BLOCK_U64, ENTRY_HEADER, ENTRY_HEADER_U64, EntryHeader, Ident, align_up, crc, usize_of,
};
use crate::io::{ReadBytes, read_bytes};

/// The most bytes one run reads, unless one entry alone is larger.
pub(crate) const RUN_BYTES: u64 = 1 << 20;

/// A gap between two entries, or between two parts of a hint file, of this
/// many bytes or fewer is read through: one more block costs less than one more
/// call.
pub(crate) const RUN_GAP: u64 = BLOCK_U64;

/// An entry the caller expects at `offset`, with the identity and header
/// CRC it must hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Want {
    pub offset: u64,
    pub ident: Ident,
    pub entry_crc: u32,
}

impl Want {
    /// The offset past the entry's payload.
    pub(crate) fn end(&self) -> u64 {
        self.offset + ENTRY_HEADER_U64 + u64::from(self.ident.key_len) + u64::from(self.ident.len)
    }
}

/// Split `wants` into runs: ranges of indexes into `wants`, each read with
/// one call.
///
/// `wants` must be in offset order: a run starts at its first entry, so an
/// entry before it would read as damaged. Every caller sorts by offset (the
/// keydir's entries) or walks a batch, whose entries are in order.
pub(crate) fn plan(wants: &[Want]) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let Some(first) = wants.first() else {
        return runs;
    };
    let mut start = 0;
    let mut run_start = first.offset / BLOCK_U64 * BLOCK_U64;
    let mut run_end = align_up(first.end(), BLOCK_U64);
    for (index, want) in wants.iter().enumerate().skip(1) {
        debug_assert!(
            want.offset >= wants[index - 1].offset,
            "wants are in offset order"
        );
        let block = want.offset / BLOCK_U64 * BLOCK_U64;
        let end = align_up(want.end(), BLOCK_U64);
        let gap = block.saturating_sub(run_end);
        if gap > RUN_GAP || end.max(run_end) - run_start > RUN_BYTES {
            runs.push(start..index);
            start = index;
            run_start = block;
            run_end = end;
        } else {
            run_end = run_end.max(end);
        }
    }
    runs.push(start..wants.len());
    runs
}

/// An entry a run holds intact.
pub(crate) struct Checked<'a> {
    pub header: EntryHeader,
    pub payload: &'a [u8],
}

/// The bytes of one run of a data file.
pub(crate) struct Run {
    /// The file offset of `bytes[0]`.
    start: u64,
    bytes: ReadBytes,
    /// A second read of the entries that the first one found damaged, and the
    /// file offset of its first byte.
    again: Option<(u64, ReadBytes)>,
}

impl Run {
    /// The header, key and payload of `want`, when its entry is in this
    /// run, decodes, names `want`'s identity and header CRC, and its key and
    /// payload match their CRCs. `None`: the entry is damaged.
    pub(crate) fn checked(&self, want: &Want, tag: u32) -> Option<Checked<'_>> {
        let first = Some((self.start, &self.bytes));
        let again = self.again.as_ref().map(|(start, bytes)| (*start, bytes));
        [first, again]
            .into_iter()
            .flatten()
            .find_map(|(start, bytes)| {
                let at = usize_of(want.offset.checked_sub(start)?);
                check(bytes.get(at..)?, want, tag)
            })
    }

    /// Whether the padding after the payload of `want`, up to `stop` (the
    /// next entry, or the end of the block), reads as the zeros that the
    /// commit wrote. Bytes past the run read as zeros too; a byte that the
    /// medium failed to read does not.
    pub(crate) fn padding_is_clean(&self, want: &Want, stop: u64) -> bool {
        let at = |offset: u64| usize_of(offset.saturating_sub(self.start)).min(self.bytes.len());
        self.bytes.reads_zeros(at(want.end())..at(stop))
    }
}

/// The entry of `want` at the start of `bytes`, if it checks out.
fn check<'a>(bytes: &'a [u8], want: &Want, tag: u32) -> Option<Checked<'a>> {
    let key_len = usize::from(want.ident.key_len);
    let len = ENTRY_HEADER + key_len + usize_of(u64::from(want.ident.len));
    let (head, rest) = bytes.get(..len)?.split_at(ENTRY_HEADER);
    let (key, payload) = rest.split_at(key_len);
    // The key is checked against its CRC: the caller knows it already.
    let header = EntryHeader::decode(head, tag)?;
    (header.ident == want.ident
        && header.crc == want.entry_crc
        && crc(key) == header.ident.key_crc
        && crc(payload) == header.payload_crc)
        .then_some(Checked { header, payload })
}

/// Read the run that covers `wants` (in offset order, not empty) from a data
/// file of `data_len` bytes, to the end of its last block. What lies past
/// `data_len` is not read: an entry that ends there is damaged, as a read of it
/// alone would find. The entries that do not check out are read once more, with
/// one call for all of them, before they count as damaged: one read can come back
/// wrong over a disk that is whole.
pub(crate) async fn read_run<F: LocalStorageFile>(
    data: &BlockFile<F>,
    data_len: u64,
    wants: &[Want],
    tag: u32,
) -> std::io::Result<Run> {
    let start = wants.first().map_or(0, |want| want.offset);
    let end = wants
        .iter()
        .map(Want::end)
        .max()
        .map_or(start, |end| align_up(end, BLOCK_U64))
        .min(data_len);
    let len = usize_of(end.saturating_sub(start));
    let mut run = Run {
        start,
        bytes: read_bytes(data, start, len).await?,
        again: None,
    };
    let mut damaged = wants
        .iter()
        .filter(|want| want.end() <= end && run.checked(want, tag).is_none());
    if let Some(first) = damaged.next() {
        let end = damaged.map(Want::end).fold(first.end(), u64::max);
        let bytes = read_bytes(data, first.offset, usize_of(end - first.offset)).await?;
        run.again = Some((first.offset, bytes));
    }
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::{RUN_BYTES, Want, plan};
    use crate::format::{BLOCK_U64, ENTRY_HEADER_U64, Ident, Kind};

    fn want(offset: u64, len: u32) -> Want {
        Want {
            offset,
            ident: Ident {
                kind: Kind::Put,
                bounds: 0,
                index: 0,
                count: 1,
                key_len: 0,
                split: 0,
                len,
                batch: 1,
                stamp: offset,
                id: [0; crate::ID_SIZE],
                key_crc: 0,
            },
            entry_crc: 0,
        }
    }

    #[test]
    fn no_wants_no_runs() {
        assert_eq!(plan(&[]), Vec::<std::ops::Range<usize>>::new());
    }

    #[test]
    fn a_full_batch_of_small_entries_is_one_run() {
        // 1,024 entries of 64 B: 128 KiB, one run.
        let wants: Vec<Want> = (0..1024)
            .map(|index| want(BLOCK_U64 + index * (ENTRY_HEADER_U64 + 64), 64))
            .collect();
        assert_eq!(plan(&wants), vec![0..1024]);
    }

    #[test]
    fn a_gap_of_one_block_is_read_through_and_two_are_not() {
        let one = [want(BLOCK_U64, 64), want(3 * BLOCK_U64, 64)];
        assert_eq!(plan(&one), vec![0..2]);
        let two = [want(BLOCK_U64, 64), want(4 * BLOCK_U64, 64)];
        assert_eq!(plan(&two), vec![0..1, 1..2]);
    }

    #[test]
    fn a_run_stops_at_its_size_limit() {
        let len = u32::try_from(BLOCK_U64 - ENTRY_HEADER_U64).expect("fits");
        let per_run = RUN_BYTES / BLOCK_U64;
        let wants: Vec<Want> = (0..=per_run)
            .map(|index| want(index * BLOCK_U64, len))
            .collect();
        let per_run = usize::try_from(per_run).expect("fits");
        assert_eq!(plan(&wants), vec![0..per_run, per_run..per_run + 1]);
    }

    #[test]
    fn an_entry_larger_than_a_run_is_a_run_alone() {
        let big = u32::try_from(2 * RUN_BYTES).expect("fits");
        let wants = [
            want(0, 64),
            want(BLOCK_U64, big),
            want(BLOCK_U64 + 2 * RUN_BYTES + BLOCK_U64, 64),
        ];
        assert_eq!(plan(&wants), vec![0..1, 1..2, 2..3]);
    }
}
