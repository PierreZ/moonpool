//! A file pair: `N.data`, the entries, and `N.hint`, their hint records.
//! Bitcask's `N.bitcask.data` and `N.bitcask.hint`
//! (`bitcask_fileops:create_file/3`, `mk_filename/2`, `hintfile_name/1`).
//!
//! Both files start with the same [`FileHeader`], one copy each, so a fault
//! on one header leaves the other. A pair is created whole before any batch
//! goes into it: both headers durable, then the directory synced.

use std::collections::BTreeMap;
use std::io;

use moonpool_core::{BlockFile, DirectIo, LocalStorageFile, LocalStorageProvider, OpenOptions};

use crate::format::{BLOCK, BLOCK_U64, FileHeader};
use crate::io::{block_buf, write_blocks_durable};
use crate::meta::META_RECORD;
use crate::stretch::Stretches;

/// The chance a simulation reboots at a moment the journal names.
pub(crate) const HINT_PROB: f64 = 0.05;

/// The copy of the header each file holds.
pub(crate) const DATA_COPY: u8 = 0;
pub(crate) const HINT_COPY: u8 = 1;

/// The name of pair `number`'s data file.
pub(crate) fn data_name(number: u64) -> String {
    format!("{number:020}.data")
}

/// The name of pair `number`'s hint file.
pub(crate) fn hint_name(number: u64) -> String {
    format!("{number:020}.hint")
}

/// The pair a file name belongs to, and whether it is the hint file.
pub(crate) fn parse_name(name: &str) -> Option<(u64, bool)> {
    let (stem, hint) = if let Some(stem) = name.strip_suffix(".data") {
        (stem, false)
    } else {
        (name.strip_suffix(".hint")?, true)
    };
    if stem.len() != 20 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((stem.parse().ok()?, hint))
}

/// The identifier of the record of pair `number`'s header, for a journal
/// that declares it (see [`declare_header`]): the identifiers just below
/// [`META_RECORD`], one for each pair (pair numbers start at 1).
pub(crate) fn header_record(number: u64) -> u64 {
    META_RECORD - number
}

/// Declare the header of pair `number` in `dir` as one record with no
/// shard, its two copies (block 0 of the data file and block 0 of the hint
/// file) its locations (see `moonpool_buggify::record`): the open reads
/// either copy, so damage on one is read around, and on both the pair is
/// unusable and the journal does not open (`OpenError::BadFile`). Said
/// before the writes of the copies, as the meta file's record is.
pub(crate) fn declare_header(dir: &str, number: u64) {
    moonpool_buggify::record!(
        "",
        header_record(number),
        [
            (format!("{dir}/{}", data_name(number)), 0..BLOCK_U64),
            (format!("{dir}/{}", hint_name(number)), 0..BLOCK_U64),
        ]
    );
}

/// An open pair.
pub(crate) struct Pair<F> {
    pub data: BlockFile<F>,
    pub hint: BlockFile<F>,
    /// The header both files hold: the scrub rewrites a damaged copy from
    /// it.
    pub header: FileHeader,
    /// The parts that its batches are cut in.
    pub stretches: Stretches,
}

impl<F: LocalStorageFile> Pair<F> {
    /// Whether no batch, and no growth for one, ever went into this pair:
    /// its files hold nothing past their header. A crash in
    /// [`create`] can leave a file with no header yet.
    pub(crate) async fn is_unused(&self) -> io::Result<bool> {
        Ok(self.data.get_ref().size().await? <= BLOCK_U64
            && self.hint.get_ref().size().await? <= BLOCK_U64)
    }
}

pub(crate) async fn open_file<P: LocalStorageProvider>(
    provider: &P,
    path: &str,
    direct_io: DirectIo,
) -> io::Result<BlockFile<P::File>> {
    let file = provider
        .open(path, OpenOptions::read_write().direct_io(direct_io))
        .await?;
    BlockFile::new(file, BLOCK)
}

/// Create pair `header.number`: both files with their header copy, durable,
/// then the directory synced. A file left by a crashed creation is replaced.
/// With `record`, the two header copies are declared as one record first
/// ([`declare_header`]).
///
/// The files are created buffered (direct I/O cannot be required of a file
/// an open creates) and reopened with `direct_io` once they are durable.
pub(crate) async fn create<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
    header: &FileHeader,
    (direct_io, record): (DirectIo, bool),
) -> io::Result<Pair<P::File>> {
    if record {
        declare_header(dir, header.number);
    }
    let mut files = Vec::with_capacity(2);
    for (name, copy) in [
        (data_name(header.number), DATA_COPY),
        (hint_name(header.number), HINT_COPY),
    ] {
        let path = format!("{dir}/{name}");
        if provider.exists(&path).await? {
            provider.delete(&path).await?;
        }
        let file = provider
            .open(
                &path,
                OpenOptions::create_new_write()
                    .read(true)
                    .direct_io(DirectIo::Disabled),
            )
            .await?;
        let file = BlockFile::new(file, BLOCK)?;
        let mut block = block_buf(BLOCK);
        header.encode(copy, block.as_mut_slice());
        write_blocks_durable(&file, 0, block).await?;
        files.push(file);
    }
    // A power loss here may lose either name: the pair holds nothing yet,
    // and the next open deletes what is left of it.
    moonpool_buggify::hint!(
        "journal: new file pair written, directory not synced",
        HINT_PROB
    )
    .await;
    provider.sync_dir(dir).await?;
    if direct_io != DirectIo::Disabled {
        drop(files);
        return Ok(Pair {
            data: open_file(
                provider,
                &format!("{dir}/{}", data_name(header.number)),
                direct_io,
            )
            .await?,
            hint: open_file(
                provider,
                &format!("{dir}/{}", hint_name(header.number)),
                direct_io,
            )
            .await?,
            header: *header,
            stretches: Stretches::default(),
        });
    }
    let hint = files.pop().expect("two files");
    let data = files.pop().expect("two files");
    Ok(Pair {
        data,
        hint,
        header: *header,
        stretches: Stretches::default(),
    })
}

/// Cut the files of a pair at its ends (those that its successor's header
/// fences it at, or its last batch): what lies past them (the zeros the
/// active files were grown with, a torn batch) is never read again. The cut
/// is durable when this returns. A crash before that may keep the old
/// lengths, and the next open cuts the files again: else a file keeps those
/// bytes for ever, with the space they take and any damage in them, which
/// nothing reads or repairs.
pub(crate) async fn trim<F: LocalStorageFile>(
    pair: &Pair<F>,
    data_end: u64,
    hint_end: u64,
) -> io::Result<()> {
    for (file, end) in [(&pair.data, data_end), (&pair.hint, hint_end)] {
        if file.get_ref().size().await? > end {
            file.get_ref().set_len(end).await?;
            file.get_ref().sync_all().await?;
        }
    }
    Ok(())
}

/// Cut each sealed pair of `pairs` again where the header of the next one
/// fences it: a crash before the first cut was synced leaves it too long.
/// `headers` are those of `pairs`, in order.
pub(crate) async fn trim_sealed<F: LocalStorageFile>(
    pairs: &BTreeMap<u64, Pair<F>>,
    headers: &[FileHeader],
) -> io::Result<()> {
    for (sealed, next) in pairs.values().zip(headers.iter().skip(1)) {
        trim(sealed, next.prev_data_end, next.prev_hint_end).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        assert_eq!(parse_name(&data_name(42)), Some((42, false)));
        assert_eq!(parse_name(&hint_name(7)), Some((7, true)));
        assert_eq!(parse_name("meta"), None);
        assert_eq!(parse_name("42.data"), None);
        assert_eq!(parse_name("seg-00000000000000000001.wal"), None);
    }
}
