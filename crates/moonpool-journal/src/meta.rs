//! The meta file: CLSTORE's metainfo, in two checksummed copies far apart
//! in one file.
//!
//! The copies are written **one after the other**, each followed by a sync,
//! and only once the commit's batch is durable. At most
//! one copy is ever in flight, so a crash tears at most the one being
//! written. Then both are **read back from the device**, and one that does
//! not hold the value is written again: only then is the value acknowledged.
//! So both copies of an acknowledged value were whole, and one fault since
//! never rolls the metainfo back (`LogCabin` and canonical/raft alternate
//! between their copies instead, which costs one write per update and loses
//! that guarantee).
//!
//! The read is needed because one misdirected write breaks both copies: the
//! write of copy B that lands on copy A damages the new value there and
//! leaves the old one, valid, in copy B. The next open would take the old
//! value and see nothing wrong. Two files would not prevent it: a device can
//! put a write anywhere. A crash before the read is over loses only a value
//! that nobody was told is durable.
//!
//! Opening picks the valid copy with the higher sequence number and rewrites
//! the other from it; two valid copies of one sequence that disagree are
//! damage, and so are two damaged copies: [`OpenError::MetaLost`].

use moonpool_core::{BlockFile, DirectIo, LocalStorageFile, LocalStorageProvider, OpenOptions};

use crate::format::{
    BLOCK, BLOCK_U64, META_BETWEEN, META_COPY, META_COPY_B_AT, META_FILE_BLOCKS, Meta, VERSION,
};
use crate::io::{
    block_buf, fill, is_filled, read_decoded, read_from_device, write_blocks, write_blocks_durable,
    write_filler,
};
use crate::{JournalId, OpenError};

pub(crate) const META_NAME: &str = "meta";
pub(crate) const META_TMP: &str = "meta.tmp";

/// How often [`MetaFile::settle`] reads the copies before it gives up on the
/// device. A sound device needs one round and a single fault two; the bound
/// only ends the loop on a device that keeps nothing.
const SETTLE_ROUNDS: u32 = 64;

/// Which copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Copy {
    A = 0,
    B = 1,
}

impl Copy {
    fn block(self) -> u64 {
        match self {
            Copy::A => 0,
            Copy::B => META_COPY_B_AT / BLOCK_U64,
        }
    }
}

/// The identifier of the meta file's record, for a journal that declares
/// it (one that names no shard and claims copies): far from every position
/// a journal of `u64` keys writes in practice.
pub(crate) const META_RECORD: u64 = u64::MAX - 1;

pub(crate) struct MetaFile<F> {
    file: BlockFile<F>,
    /// The path of the meta file, when each write of a copy is declared as
    /// the meta's record (see [`declare`]).
    record: Option<String>,
}

/// Declare the meta file at `path` as one record with no shard, its two
/// copies its locations (see `moonpool_buggify::record`): the open reads
/// either copy, so damage on one is read around, and on both the journal
/// is lost ([`OpenError::MetaLost`]). Said before each write of a copy:
/// the other copy keeps its bytes.
fn declare(path: &str) {
    moonpool_buggify::record!(
        "",
        META_RECORD,
        [
            (path, 0..META_COPY as u64),
            (path, META_COPY_B_AT..META_COPY_B_AT + META_COPY as u64),
        ]
    );
}

impl<F: LocalStorageFile> MetaFile<F> {
    /// Create the meta file with both copies of `meta`: written to a
    /// temporary name, synced, then published by a rename and a directory
    /// sync. The rename is the journal's birth: until it is durable, there
    /// is no journal here.
    pub async fn create<P: LocalStorageProvider<File = F>>(
        provider: &P,
        dir: &str,
        meta: &Meta,
        record: bool,
    ) -> Result<Self, OpenError> {
        let temporary = format!("{dir}/{META_TMP}");
        if provider.exists(&temporary).await? {
            provider.delete(&temporary).await?;
        }
        let file = provider
            .open(&temporary, OpenOptions::create_new_write().read(true))
            .await?;
        let file = BlockFile::new(file, BLOCK)?;
        let mut image = block_buf(crate::format::usize_of(META_FILE_BLOCKS * BLOCK_U64));
        meta.encode(Copy::A as u8, &mut image[..META_COPY]);
        let b_at = crate::format::usize_of(META_COPY_B_AT);
        fill(&mut image[META_COPY..b_at]);
        meta.encode(Copy::B as u8, &mut image[b_at..b_at + META_COPY]);
        if record {
            declare(&temporary);
        }
        write_blocks(&file, 0, image).await?;
        file.sync().await?;
        drop(file);
        provider
            .rename(&temporary, &format!("{dir}/{META_NAME}"))
            .await?;
        provider.sync_dir(dir).await?;
        let meta_file = Self {
            file: open_file(provider, dir).await?,
            record: record.then(|| format!("{dir}/{META_NAME}")),
        };
        // One write held both copies: the device may have lost it whole.
        meta_file.settle(meta).await?;
        Ok(meta_file)
    }

    /// Open the meta file and choose its current value. `Ok(None)`: there
    /// is no meta file (and the caller decides what that means). Returns the
    /// value and whether a copy was rewritten from its twin.
    pub async fn open<P: LocalStorageProvider<File = F>>(
        provider: &P,
        dir: &str,
        journal: JournalId,
        record: bool,
    ) -> Result<Option<(Self, Meta, bool)>, OpenError> {
        if !provider.exists(&format!("{dir}/{META_NAME}")).await? {
            return Ok(None);
        }
        let file = open_file(provider, dir).await?;
        if file.size_in_blocks().await? != META_FILE_BLOCKS {
            return Err(OpenError::MetaLost);
        }
        // A predecessor's unsynced copy may sit in the page cache (it
        // restarted without a power loss): it reaches the disk before the
        // other copy is touched, since two copies in flight at once can both
        // be torn by one crash. A copy whose write failed may sit there too,
        // marked clean but never on the device: it is dropped, so the choice
        // is made on what a power loss keeps.
        read_from_device(&file).await?;
        let meta_file = Self {
            file,
            record: record.then(|| format!("{dir}/{META_NAME}")),
        };
        let (meta, stale) = meta_file.choose(journal).await?;
        if stale {
            // The caller acts on this value, so it is held to what an update
            // is: a crash may have left it in one copy only.
            meta_file.settle(&meta).await?;
        }
        Ok(Some((meta_file, meta, stale)))
    }

    /// The current value, and whether a copy does not hold it: the valid
    /// copy with the higher sequence number. Two damaged copies, or two valid
    /// copies of one sequence that disagree, are [`OpenError::MetaLost`]. With
    /// no valid copy, an intact copy of another version is
    /// [`OpenError::UnsupportedVersion`]: a copy of this version wins over it.
    async fn choose(&self, journal: JournalId) -> Result<(Meta, bool), OpenError> {
        let a = self.read(Copy::A).await?;
        let b = self.read(Copy::B).await?;
        let (a, b) = match (a, b) {
            (Err(Some(found)), Err(_)) | (Err(None), Err(Some(found))) => {
                return Err(OpenError::UnsupportedVersion {
                    found,
                    supported: VERSION,
                });
            }
            (a, b) => (a.ok(), b.ok()),
        };
        let (meta, stale) = match (a, b) {
            (Some(a), Some(b)) if a == b => (a, false),
            (Some(a), Some(b)) if a.seq == b.seq => return Err(OpenError::MetaLost),
            (Some(a), Some(b)) if a.seq > b.seq => (a, true),
            (Some(a), None) => (a, true),
            (_, Some(b)) => (b, true),
            (None, None) => return Err(OpenError::MetaLost),
        };
        if meta.journal != journal {
            return Err(OpenError::WrongJournal {
                found: meta.journal.0,
            });
        }
        Ok((meta, stale))
    }

    /// The metainfo of a closed journal, read only: no sync, no repair,
    /// nothing created. `Ok(None)` where there is no meta file.
    ///
    /// The clean cached pages are dropped first, so a copy whose write
    /// failed (fsyncgate) is not read as written. Without a sync, a
    /// predecessor's unsynced copy may still be read: the open that follows
    /// makes it durable before it reads it. A crash between the two copies of
    /// an update leaves the new value in one of them, which nobody was told
    /// is durable and which one fault can still take: only an open makes it
    /// safe to act on.
    pub async fn peek<P: LocalStorageProvider<File = F>>(
        provider: &P,
        dir: &str,
        journal: JournalId,
    ) -> Result<Option<Meta>, OpenError> {
        let path = format!("{dir}/{META_NAME}");
        if !provider.exists(&path).await? {
            return Ok(None);
        }
        let file = provider.open(&path, OpenOptions::read_only()).await?;
        let file = BlockFile::new(file, BLOCK)?;
        if file.size_in_blocks().await? != META_FILE_BLOCKS {
            return Err(OpenError::MetaLost);
        }
        file.get_ref().drop_cache().await?;
        let (meta, _) = Self { file, record: None }.choose(journal).await?;
        Ok(Some(meta))
    }

    /// One copy: `Ok` when it is valid, else `Err` with the version of an
    /// intact copy of another version (`None`: damaged).
    async fn read(&self, copy: Copy) -> std::io::Result<Result<Meta, Option<u16>>> {
        let decode = |block: &[u8]| Meta::decode(block, copy as u8);
        let at = copy.block() * BLOCK_U64;
        let (block, meta) = read_decoded(&self.file, at, META_COPY, decode).await?;
        Ok(meta.ok_or_else(|| Meta::other_version(&block)))
    }

    /// Write one copy, durable on return. Only its blocks: the file must
    /// hold no other unsynced write.
    async fn write_durable(&self, copy: Copy, meta: &Meta) -> std::io::Result<()> {
        let mut block = block_buf(META_COPY);
        meta.encode(copy as u8, block.as_mut_slice());
        if let Some(path) = &self.record {
            declare(path);
        }
        write_blocks_durable(&self.file, copy.block(), block).await?;
        Ok(())
    }

    /// Read both copies from the device and rewrite each that is not
    /// `held`, the value this open holds, one copy at a time. Returns how
    /// many copies were rewritten. Both copies damaged is no loss here: the
    /// open holds the value, so both are written again.
    ///
    /// The blocks between the copies hold only filler and no open reads
    /// them. They are written again when they do not read as filler: damage
    /// there is lost on nobody, but a simulator that counts it (a byte with
    /// no key costs the whole copy, see `moonpool_buggify::record!`) sees it
    /// go. A meta file that is whole gets no write.
    pub async fn scrub(&self, held: &Meta) -> std::io::Result<u32> {
        read_from_device(&self.file).await?;
        let repaired = self.settle(held).await?;
        if !is_filled(&self.file, META_COPY as u64, META_BETWEEN).await? {
            write_filler(&self.file, META_COPY as u64 / BLOCK_U64, META_BETWEEN).await?;
        }
        Ok(repaired)
    }

    /// Read both copies from the device until both hold `held`, and write
    /// each that does not again, one copy at a time. Returns how many writes
    /// that took.
    ///
    /// Every write of a copy ends here before its value counts as durable:
    /// the device can report success for a write that it put elsewhere, on
    /// the other copy too, or nowhere.
    ///
    /// The read has to come from the device: the page cache holds what was
    /// written, not what the device did with it. The file is open for direct
    /// I/O where the file system has it ([`open_file`]), which passes the
    /// cache by. Elsewhere the cached pages are dropped first. None of them
    /// is dirty, since each write of the file was durable on return, but the
    /// kernel may keep some, and off Linux it keeps all: there the check can
    /// read the cache and see nothing wrong. The cache inside a drive is a
    /// limit too: no portable call reads past it.
    ///
    /// # Errors
    /// Any I/O error, and a device on which the copies do not settle in
    /// [`SETTLE_ROUNDS`] rounds, one good copy or not: the next fault would
    /// take the value.
    async fn settle(&self, held: &Meta) -> std::io::Result<u32> {
        let mut rewritten = 0;
        for _ in 0..SETTLE_ROUNDS {
            self.file.get_ref().drop_cache().await?;
            let before = rewritten;
            for copy in [Copy::A, Copy::B] {
                if self.read(copy).await?.ok().as_ref() != Some(held) {
                    self.write_durable(copy, held).await?;
                    rewritten += 1;
                }
            }
            if rewritten == before {
                return Ok(rewritten);
            }
        }
        Err(std::io::Error::other(format!(
            "the device does not keep both copies of the metainfo: \
             written again {rewritten} times in {SETTLE_ROUNDS} rounds"
        )))
    }

    /// Replace the value: copy A, durable, then copy B, durable, so at most
    /// one copy is ever in flight, then both read back
    /// ([`settle`](Self::settle)). Each copy is one durable write where a
    /// write and a sync were two. The file never changes size, and every
    /// write to it is durable before the call that made it returns (a failed
    /// one poisons the journal, and the next open syncs first), so each copy
    /// is the file's only unsynced write and data-only durability of its
    /// block is the whole barrier.
    pub async fn update(&self, meta: &Meta) -> std::io::Result<()> {
        self.write_durable(Copy::A, meta).await?;
        self.write_durable(Copy::B, meta).await?;
        self.settle(meta).await?;
        Ok(())
    }
}

/// Open the meta file, for direct I/O where the file system has it: the
/// copies are read back after each write, and the page cache would answer
/// for the device ([`MetaFile::settle`]). A device whose direct I/O needs
/// more than a [`BLOCK`] of alignment gets a buffered file.
async fn open_file<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
) -> std::io::Result<BlockFile<P::File>> {
    let path = format!("{dir}/{META_NAME}");
    let direct = OpenOptions::read_write().direct_io(DirectIo::Optional);
    if let Ok(file) = BlockFile::new(provider.open(&path, direct).await?, BLOCK) {
        return Ok(file);
    }
    BlockFile::new(
        provider.open(&path, OpenOptions::read_write()).await?,
        BLOCK,
    )
}

/// Remove a meta file a crashed `create` left under its temporary name.
pub(crate) async fn remove_leftover<P: LocalStorageProvider>(
    provider: &P,
    dir: &str,
) -> std::io::Result<()> {
    let temporary = format!("{dir}/{META_TMP}");
    if provider.exists(&temporary).await? {
        provider.delete(&temporary).await?;
    }
    Ok(())
}
