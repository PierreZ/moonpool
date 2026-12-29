//! The copy-on-write pager: logical pages over one file, two headers, and
//! the order of writes and syncs that keeps a store whole across a crash.
//!
//! The tree names nodes by logical page and changes them in place. The
//! pager keeps a map from each logical page to the physical page that holds
//! it and that page's checksum. A commit writes each changed node to a new
//! physical page, never over one that a valid header reaches. The checksum
//! lives in the map, not in the page, so a write that the device lost or put
//! elsewhere is caught too: the page then holds other bytes than the map
//! expects. This is Redwood's order (`DWALPager::commit_impl`,
//! `redwood-now.cpp` 3730): the pages, then a sync, then the header, then a
//! sync.
//!
//! # The file
//!
//! Every block is one page of [`Limits::page_size`] bytes. Blocks 0 and 1
//! hold the two header slots; the header of commit `n` goes to slot `n % 2`,
//! so a commit overwrites the older header. Every other block is a physical
//! page: a node, a chunk of the map, or a page of the commit's record (the
//! tree's state and the pager's lists).
//!
//! # Two valid headers
//!
//! An open takes the newer valid header and falls back to the older one when
//! the newer one's record or map is damaged. So both headers must stay
//! whole: a page that commit `n` replaces or frees is still reached by
//! header `n - 1`, and is reused only once commit `n + 1` is durable.
//! Redwood's `DelayedFreePage` (`redwood-now.cpp` 2129) has the same rule.
//!
//! # Failures
//!
//! A failed write or sync poisons the store: the store above stops, and the
//! caller opens it again. A sync is never retried (fsyncgate: a failed
//! writeback can leave pages that read as written and never reach the
//! device). The open reads from the device, not from the page cache, as the
//! journal's `read_from_device` does.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use moonpool_core::{AlignedBuf, BlockFile, LocalStorageFile};

use crate::Version;
use crate::config::Limits;
use crate::node::{Node, PageId};
use crate::pages::{PageFault, Pages};
use crate::tree::{RootRef, TreeState};

/// The first bytes of a header.
const MAGIC: u32 = 0x5356_504D; // "MPVS"
/// The format of the file. No compatibility: a prototype.
pub(crate) const FORMAT: u16 = 1;
/// The physical pages before the first one that holds data: the header slots.
const FIRST_PAGE: u64 = 2;
/// The bytes of a header before its list of record pages.
const HEADER_FIXED: usize = 4 + 2 + 4 + 4 + 4 + 16 + 8 * 4 + 4;
/// The bytes of one `(physical page, checksum)` pair.
const SLOT: usize = 12;

/// The `hint!` probability at the moments of a commit where a power loss
/// matters.
const HINT_PROB: f64 = 0.2;

/// Where a page is, and what its bytes must sum to. `page == 0` is no page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Slot {
    pub(crate) page: u64,
    pub(crate) crc: u32,
}

/// A header: what one commit made durable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) seq: u64,
    pub(crate) store: u128,
    pub(crate) page_size: u32,
    pub(crate) max_key: u32,
    pub(crate) max_value: u32,
    pub(crate) durable: Version,
    pub(crate) horizon: Version,
    /// The length of the commit's record, in bytes.
    pub(crate) record_len: u64,
    /// The pages of the record, in order.
    pub(crate) record: Vec<Slot>,
}

impl Header {
    /// The most record pages a header of `page_size` bytes lists.
    fn capacity(page_size: usize) -> usize {
        (page_size - HEADER_FIXED - 4) / SLOT
    }

    fn encode(&self, out: &mut [u8]) {
        out.fill(0);
        let mut w = Writer::new(out);
        w.u32(MAGIC);
        w.u16(FORMAT);
        w.u32(self.page_size);
        w.u32(self.max_key);
        w.u32(self.max_value);
        w.bytes(&self.store.to_le_bytes());
        w.u64(self.seq);
        w.u64(self.durable);
        w.u64(self.horizon);
        w.u64(self.record_len);
        w.u32(u32::try_from(self.record.len()).expect("a header lists few pages"));
        for slot in &self.record {
            w.u64(slot.page);
            w.u32(slot.crc);
        }
        let end = out.len() - 4;
        let crc = crc32c::crc32c(&out[..end]);
        out[end..].copy_from_slice(&crc.to_le_bytes());
    }

    /// The header in `bytes`, if they hold a whole one.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let end = bytes.len().checked_sub(4)?;
        let crc = u32::from_le_bytes(bytes[end..].try_into().ok()?);
        if crc32c::crc32c(&bytes[..end]) != crc {
            return None;
        }
        let mut r = Reader::new(&bytes[..end]);
        if r.u32()? != MAGIC || r.u16()? != FORMAT {
            return None;
        }
        let page_size = r.u32()?;
        let max_key = r.u32()?;
        let max_value = r.u32()?;
        let store = u128::from_le_bytes(r.bytes(16)?.try_into().ok()?);
        let seq = r.u64()?;
        let durable = r.u64()?;
        let horizon = r.u64()?;
        let record_len = r.u64()?;
        let count = usize::try_from(r.u32()?).ok()?;
        let mut record = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            record.push(Slot {
                page: r.u64()?,
                crc: r.u32()?,
            });
        }
        Some(Self {
            seq,
            store,
            page_size,
            max_key,
            max_value,
            durable,
            horizon,
            record_len,
            record,
        })
    }
}

/// The commit's record: the tree's state and the pager's lists, written as
/// ordinary pages that the header lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) roots: Vec<RootRef>,
    pub(crate) dead: Vec<(Version, PageId)>,
    pub(crate) next_logical: PageId,
    pub(crate) logical_free: Vec<PageId>,
    pub(crate) next_page: u64,
    /// Physical pages free for any commit after this one.
    pub(crate) usable: Vec<u64>,
    /// Physical pages freed by commit `tag`: reusable once commit `tag + 1`
    /// is durable.
    pub(crate) pending: Vec<(u64, u64)>,
    /// The logical pages the map covers.
    pub(crate) map_len: u64,
    /// The chunks of the map, in order.
    pub(crate) chunks: Vec<Slot>,
}

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let put = |out: &mut Vec<u8>, value: u64| out.extend_from_slice(&value.to_le_bytes());
        put(&mut out, self.roots.len() as u64);
        for root in &self.roots {
            put(&mut out, root.start);
            put(&mut out, root.page);
            out.push(root.level);
        }
        put(&mut out, self.dead.len() as u64);
        for (death, page) in &self.dead {
            put(&mut out, *death);
            put(&mut out, *page);
        }
        put(&mut out, self.next_logical);
        put(&mut out, self.logical_free.len() as u64);
        for page in &self.logical_free {
            put(&mut out, *page);
        }
        put(&mut out, self.next_page);
        put(&mut out, self.usable.len() as u64);
        for page in &self.usable {
            put(&mut out, *page);
        }
        put(&mut out, self.pending.len() as u64);
        for (tag, page) in &self.pending {
            put(&mut out, *tag);
            put(&mut out, *page);
        }
        put(&mut out, self.map_len);
        put(&mut out, self.chunks.len() as u64);
        for chunk in &self.chunks {
            put(&mut out, chunk.page);
            out.extend_from_slice(&chunk.crc.to_le_bytes());
        }
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        let mut record = Self::default();
        for _ in 0..r.len()? {
            record.roots.push(RootRef {
                start: r.u64()?,
                page: r.u64()?,
                level: r.u8()?,
            });
        }
        for _ in 0..r.len()? {
            record.dead.push((r.u64()?, r.u64()?));
        }
        record.next_logical = r.u64()?;
        for _ in 0..r.len()? {
            record.logical_free.push(r.u64()?);
        }
        record.next_page = r.u64()?;
        for _ in 0..r.len()? {
            record.usable.push(r.u64()?);
        }
        for _ in 0..r.len()? {
            record.pending.push((r.u64()?, r.u64()?));
        }
        record.map_len = r.u64()?;
        for _ in 0..r.len()? {
            record.chunks.push(Slot {
                page: r.u64()?,
                crc: r.u32()?,
            });
        }
        r.done().then_some(record)
    }
}

/// A node in the cache.
struct Cached {
    node: Node,
    /// When it was last used, for a clean node; `None` for a dirty one,
    /// which stays until the commit makes it durable.
    tick: Option<u64>,
}

/// Why an open found no usable state.
#[derive(Debug)]
pub(crate) enum Unusable {
    /// The header's record or map is damaged.
    Damaged(String),
    Io(io::Error),
}

impl From<io::Error> for Unusable {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The pager.
pub(crate) struct Pager<F> {
    file: BlockFile<F>,
    page_size: usize,
    cache_bytes: usize,
    /// The header of the last durable commit.
    pub(crate) header: Header,
    /// The durable version of the header before it, when that header is
    /// valid: an open may fall back to it.
    pub(crate) older_durable: Option<Version>,

    map: Vec<Slot>,
    logical_free: BTreeSet<PageId>,
    next_logical: PageId,
    /// The map's chunks, and those that changed since the last commit.
    chunks: Vec<Slot>,
    dirty_chunks: BTreeSet<usize>,

    cache: BTreeMap<PageId, Cached>,
    /// Clean nodes by last use.
    lru: BTreeMap<u64, PageId>,
    tick: u64,
    clean: usize,
    dirty: BTreeSet<PageId>,

    next_page: u64,
    usable: BTreeSet<u64>,
    pending: Vec<(u64, u64)>,
}

/// Map entries in one chunk page.
fn per_chunk(page_size: usize) -> usize {
    page_size / SLOT
}

impl<F: LocalStorageFile> Pager<F> {
    /// A pager over `file` for a new store: nothing written yet. The first
    /// commit writes header 1.
    pub(crate) fn new(
        file: BlockFile<F>,
        limits: &Limits,
        cache_bytes: usize,
        store: u128,
    ) -> Self {
        Self {
            file,
            page_size: limits.page_size,
            cache_bytes,
            header: Header {
                seq: 0,
                store,
                page_size: u32::try_from(limits.page_size).expect("a page is small"),
                max_key: u32::try_from(limits.max_key).expect("a key limit is small"),
                max_value: u32::try_from(limits.max_value).expect("a value limit is small"),
                durable: 0,
                horizon: 0,
                record_len: 0,
                record: Vec::new(),
            },
            older_durable: None,
            map: Vec::new(),
            logical_free: BTreeSet::new(),
            next_logical: 0,
            chunks: Vec::new(),
            dirty_chunks: BTreeSet::new(),
            cache: BTreeMap::new(),
            lru: BTreeMap::new(),
            tick: 0,
            clean: 0,
            dirty: BTreeSet::new(),
            next_page: FIRST_PAGE,
            usable: BTreeSet::new(),
            pending: Vec::new(),
        }
    }

    /// The two header slots, read from the device: each one that holds a
    /// whole header of this store's slot.
    pub(crate) async fn headers(file: &BlockFile<F>) -> io::Result<[Option<Header>; 2]> {
        file.sync_data().await?;
        file.get_ref().drop_cache().await?;
        let mut found = [None, None];
        for (at, slot) in found.iter_mut().enumerate() {
            let at = at as u64;
            // A slot that does not decode is read once more: a read can come
            // back wrong over a disk that is whole, and taking the older
            // header for it would roll the store back.
            for _ in 0..2 {
                if let Some(bytes) = read_page(file, at).await? {
                    *slot = Header::decode(&bytes).filter(|header| header.seq % 2 == at);
                }
                if slot.is_some() {
                    break;
                }
            }
        }
        Ok(found)
    }

    /// The record and the map of `header`, read and checked.
    pub(crate) async fn read_state(
        file: &BlockFile<F>,
        header: &Header,
    ) -> Result<(Record, Vec<Slot>), Unusable> {
        let page_size = usize::try_from(header.page_size).expect("checked against the config");
        let seq = header.seq;
        let mut bytes = Vec::with_capacity(header.record.len() * page_size);
        for (at, slot) in header.record.iter().enumerate() {
            let page = read_checked(file, *slot).await?.ok_or_else(|| {
                Unusable::Damaged(format!("page {at} of the record of commit {seq}"))
            })?;
            bytes.extend_from_slice(&page);
        }
        let len = usize::try_from(header.record_len).unwrap_or(usize::MAX);
        let record = bytes.get(..len).and_then(Record::decode).ok_or_else(|| {
            Unusable::Damaged(format!("the record of commit {seq} does not decode"))
        })?;
        let map_len = usize::try_from(record.map_len).unwrap_or(usize::MAX);
        let mut map = Vec::with_capacity(map_len.min(1 << 20));
        for (at, chunk) in record.chunks.iter().enumerate() {
            let page = read_checked(file, *chunk).await?.ok_or_else(|| {
                Unusable::Damaged(format!("chunk {at} of the map of commit {seq}"))
            })?;
            for entry in page.as_chunks::<SLOT>().0 {
                if map.len() == map_len {
                    break;
                }
                let (place, crc) = entry.split_at(8);
                map.push(Slot {
                    page: u64::from_le_bytes(place.try_into().expect("8 bytes")),
                    crc: u32::from_le_bytes(crc.try_into().expect("4 bytes")),
                });
            }
        }
        if map.len() != map_len {
            return Err(Unusable::Damaged(format!(
                "the map of commit {seq} is short"
            )));
        }
        Ok((record, map))
    }

    /// A pager at the state of `header`, whose record and map
    /// [`read_state`](Self::read_state) gave. `older_durable` is the durable
    /// version of the header just before it, when that one is valid.
    pub(crate) fn load(
        file: BlockFile<F>,
        cache_bytes: usize,
        header: Header,
        older_durable: Option<Version>,
        record: Record,
        map: Vec<Slot>,
    ) -> Self {
        let page_size = usize::try_from(header.page_size).expect("checked against the config");
        // Pages that the commit before this one freed are reused now: both
        // headers that can be valid from here on, this one and the next,
        // reach none of them.
        let seq = header.seq;
        let (pending, usable): (Vec<_>, Vec<_>) =
            record.pending.iter().partition(|(tag, _)| *tag >= seq);
        let mut pager = Self {
            file,
            page_size,
            cache_bytes,
            older_durable,
            map,
            logical_free: record.logical_free.iter().copied().collect(),
            next_logical: record.next_logical,
            chunks: record.chunks,
            dirty_chunks: BTreeSet::new(),
            cache: BTreeMap::new(),
            lru: BTreeMap::new(),
            tick: 0,
            clean: 0,
            dirty: BTreeSet::new(),
            next_page: record.next_page,
            usable: record.usable.iter().copied().collect(),
            pending,
            header,
        };
        pager
            .usable
            .extend(usable.into_iter().map(|(_, page)| page));
        pager
    }

    /// Make the header in slot `slot` invalid, durable on return: an open
    /// that fell back from it must not meet it again once a later commit
    /// reuses the pages it reaches.
    pub(crate) async fn erase_header(&self, slot: u64) -> io::Result<()> {
        let buf = self.file.buffer(1)?;
        self.file.write_blocks_aligned(slot, buf).await?;
        self.file.sync().await
    }

    /// Whether anything changed since the last commit.
    pub(crate) fn changed(&self, state: &TreeState) -> bool {
        !self.dirty.is_empty()
            || !self.dirty_chunks.is_empty()
            || state.applied != self.header.durable
            || state.horizon != self.header.horizon
            || self.header.seq == 0
    }

    /// Make `state` and every node written so far durable: commit
    /// `seq + 1`. On an error the store must stop: memory no longer says
    /// what the disk holds.
    pub(crate) async fn commit(&mut self, state: &TreeState) -> io::Result<()> {
        let seq = self.header.seq + 1;
        // The nodes, each to a new page.
        let dirty = std::mem::take(&mut self.dirty);
        for id in &dirty {
            let cached = self.cache.get(id).expect("a dirty node stays in the cache");
            let mut buf = self.file.buffer(1)?;
            buf.copy_from_slice(&cached.node.encode(self.page_size));
            let crc = crc32c::crc32c(buf.as_slice());
            let page = self.alloc_page();
            self.file.write_blocks_aligned(page, buf).await?;
            let index = usize::try_from(*id).expect("a page id fits memory");
            let old = std::mem::replace(&mut self.map[index], Slot { page, crc });
            self.release(seq, old.page);
            self.dirty_chunks.insert(index / per_chunk(self.page_size));
        }
        // The chunks of the map that changed.
        let per = per_chunk(self.page_size);
        self.chunks
            .resize(self.map.len().div_ceil(per), Slot::default());
        // A chunk the map grew into is written even when every page in it
        // was freed before this commit: the record lists it.
        let mut dirty_chunks = std::mem::take(&mut self.dirty_chunks);
        dirty_chunks.extend((0..self.chunks.len()).filter(|at| self.chunks[*at].page == 0));
        for chunk in dirty_chunks {
            if chunk >= self.chunks.len() {
                continue;
            }
            let mut buf = self.file.buffer(1)?;
            let end = self.map.len().min((chunk + 1) * per);
            for (at, slot) in self.map[chunk * per..end].iter().enumerate() {
                buf[at * SLOT..at * SLOT + 8].copy_from_slice(&slot.page.to_le_bytes());
                buf[at * SLOT + 8..(at + 1) * SLOT].copy_from_slice(&slot.crc.to_le_bytes());
            }
            let crc = crc32c::crc32c(buf.as_slice());
            let page = self.alloc_page();
            self.file.write_blocks_aligned(page, buf).await?;
            let old = std::mem::replace(&mut self.chunks[chunk], Slot { page, crc });
            self.release(seq, old.page);
        }
        // The record: its own pages come from the lists it holds, so take
        // them until the encoding fits.
        for slot in std::mem::take(&mut self.header.record) {
            self.release(seq, slot.page);
        }
        let mut pages = Vec::new();
        let bytes = loop {
            let bytes = self.record(state).encode();
            let needed = bytes.len().div_ceil(self.page_size).max(1);
            if pages.len() >= needed {
                break bytes;
            }
            pages.push(self.alloc_page());
            // A page from the usable list shortens the record; one from the
            // end of the file does not change its length.
        };
        // A record of more pages than a header lists is a store too large
        // for this prototype.
        if pages.len() > Header::capacity(self.page_size) {
            return Err(io::Error::other(
                "the store's record outgrew its header: a prototype limit",
            ));
        }
        let mut record = Vec::with_capacity(pages.len());
        for (at, page) in pages.iter().enumerate() {
            let mut buf = self.file.buffer(1)?;
            let part = &bytes[(at * self.page_size).min(bytes.len())
                ..((at + 1) * self.page_size).min(bytes.len())];
            buf[..part.len()].copy_from_slice(part);
            let crc = crc32c::crc32c(buf.as_slice());
            self.file.write_blocks_aligned(*page, buf).await?;
            record.push(Slot { page: *page, crc });
        }
        moonpool_buggify::hint!("versioned: pages written, not synced", HINT_PROB).await;
        self.file.sync().await?;
        moonpool_buggify::hint!("versioned: pages durable, header not written", HINT_PROB).await;
        let older = self.header.durable;
        let header = Header {
            seq,
            durable: state.applied,
            horizon: state.horizon,
            record_len: bytes.len() as u64,
            record,
            ..self.header.clone()
        };
        let mut buf = self.file.buffer(1)?;
        header.encode(buf.as_mut_slice());
        self.file.write_blocks_aligned(seq % 2, buf).await?;
        moonpool_buggify::hint!("versioned: header written, not synced", HINT_PROB).await;
        self.file.sync().await?;
        self.read_back(&header).await?;
        self.older_durable = (self.header.seq > 0).then_some(older);
        self.header = header;
        // Commit `seq` is durable: what commit `seq - 1` freed is reached by
        // neither header that can be valid from now on.
        let (keep, free): (Vec<_>, Vec<_>) = self.pending.iter().partition(|(tag, _)| *tag >= seq);
        self.pending = keep;
        self.usable.extend(free.into_iter().map(|(_, page)| page));
        for id in dirty {
            self.mark_clean(id);
        }
        self.evict();
        Ok(())
    }

    /// Read `header` back from the device before its commit counts: a write
    /// that the device put elsewhere or changed would otherwise leave the
    /// older header in force behind an acknowledged commit. The journal reads
    /// its metainfo back for the same reason (`moonpool-journal/src/meta.rs`).
    async fn read_back(&self, header: &Header) -> io::Result<()> {
        self.file.get_ref().drop_cache().await?;
        for _ in 0..2 {
            if let Some(bytes) = read_page(&self.file, header.seq % 2).await?
                && Header::decode(&bytes).as_ref() == Some(header)
            {
                return Ok(());
            }
        }
        Err(io::Error::other("the header did not read back as written"))
    }

    /// The record of a commit of `state`, with the pager's lists as they
    /// are now.
    fn record(&self, state: &TreeState) -> Record {
        Record {
            roots: state.roots.clone(),
            dead: state.dead.iter().copied().collect(),
            next_logical: self.next_logical,
            logical_free: self.logical_free.iter().copied().collect(),
            next_page: self.next_page,
            usable: self.usable.iter().copied().collect(),
            pending: self.pending.clone(),
            map_len: self.map.len() as u64,
            chunks: self.chunks.clone(),
        }
    }

    /// A physical page that no valid header reaches.
    fn alloc_page(&mut self) -> u64 {
        if let Some(page) = self.usable.pop_first() {
            moonpool_assertions::reachable!("versioned: a physical page was reused");
            return page;
        }
        let page = self.next_page;
        self.next_page += 1;
        page
    }

    /// `page`, reached by the durable header, is not reached by commit
    /// `seq`.
    fn release(&mut self, seq: u64, page: u64) {
        if page != 0 {
            self.pending.push((seq, page));
        }
    }

    fn mark_clean(&mut self, id: PageId) {
        if let Some(cached) = self.cache.get_mut(&id) {
            self.tick += 1;
            cached.tick = Some(self.tick);
            self.lru.insert(self.tick, id);
            self.clean += self.page_size;
        }
    }

    /// Drop clean nodes, the least recently used first, down to the bound.
    fn evict(&mut self) {
        while self.clean > self.cache_bytes {
            let Some((_, id)) = self.lru.pop_first() else {
                break;
            };
            self.cache.remove(&id);
            self.clean -= self.page_size;
        }
    }

    /// Forget a cached node.
    fn uncache(&mut self, id: PageId) {
        if let Some(tick) = self.cache.remove(&id).and_then(|cached| cached.tick) {
            self.lru.remove(&tick);
            self.clean -= self.page_size;
        }
    }

    /// Check the pager's own accounting: every physical page from the first
    /// data page to the end is reached by the map, the chunks or the
    /// record, or is usable, or pending, and only one of these. Every
    /// logical page is allocated or free, and each allocated one has a
    /// physical page or a node waiting for the commit.
    pub(crate) fn check(&self) -> Result<(), String> {
        let mut owner: BTreeMap<u64, String> = BTreeMap::new();
        let mut claim = |page: u64, what: String| -> Result<(), String> {
            if page < FIRST_PAGE || page >= self.next_page {
                return Err(format!(
                    "{what} names physical page {page}, out of the file"
                ));
            }
            if let Some(other) = owner.insert(page, what.clone()) {
                return Err(format!("physical page {page} is both {other} and {what}"));
            }
            Ok(())
        };
        for (id, slot) in self.map.iter().enumerate() {
            if slot.page != 0 {
                claim(slot.page, format!("node {id}"))?;
            }
        }
        for (at, slot) in self.chunks.iter().enumerate() {
            if slot.page != 0 {
                claim(slot.page, format!("map chunk {at}"))?;
            }
        }
        for (at, slot) in self.header.record.iter().enumerate() {
            claim(slot.page, format!("record page {at}"))?;
        }
        for page in &self.usable {
            claim(*page, "usable".to_string())?;
        }
        for (tag, page) in &self.pending {
            claim(*page, format!("pending from commit {tag}"))?;
        }
        let held = owner.len() as u64;
        if held != self.next_page - FIRST_PAGE {
            return Err(format!(
                "{} physical pages leaked",
                self.next_page - FIRST_PAGE - held
            ));
        }
        for id in 0..self.next_logical {
            let index = usize::try_from(id).expect("a page id fits memory");
            let free = self.logical_free.contains(&id);
            let placed = self.map.get(index).is_some_and(|slot| slot.page != 0);
            let dirty = self.dirty.contains(&id);
            if free && (placed || dirty) {
                return Err(format!("logical page {id} is free and in use"));
            }
            if !free && !placed && !dirty {
                return Err(format!("logical page {id} is allocated and holds nothing"));
            }
        }
        Ok(())
    }
}

impl<F: LocalStorageFile> Pages for Pager<F> {
    async fn read(&mut self, id: PageId) -> Result<Node, PageFault> {
        if let Some(cached) = self.cache.get_mut(&id) {
            if let Some(tick) = cached.tick {
                self.lru.remove(&tick);
                self.tick += 1;
                cached.tick = Some(self.tick);
                self.lru.insert(self.tick, id);
            }
            return Ok(cached.node.clone());
        }
        let index = usize::try_from(id).map_err(|_| PageFault::Damaged)?;
        let slot = self.map.get(index).copied().unwrap_or_default();
        if slot.page == 0 {
            return Err(PageFault::Damaged);
        }
        let bytes = read_checked(&self.file, slot)
            .await
            .map_err(PageFault::Io)?
            .ok_or(PageFault::Damaged)?;
        let node = Node::decode(&bytes).ok_or(PageFault::Damaged)?;
        self.tick += 1;
        self.cache.insert(
            id,
            Cached {
                node: node.clone(),
                tick: Some(self.tick),
            },
        );
        self.lru.insert(self.tick, id);
        self.clean += self.page_size;
        self.evict();
        Ok(node)
    }

    fn write(&mut self, id: PageId, node: Node) {
        assert!(!self.logical_free.contains(&id), "write to freed page {id}");
        self.uncache(id);
        self.cache.insert(id, Cached { node, tick: None });
        self.dirty.insert(id);
    }

    fn alloc(&mut self) -> PageId {
        if let Some(id) = self.logical_free.pop_first() {
            moonpool_assertions::reachable!("versioned: a freed node's page was reused");
            return id;
        }
        let id = self.next_logical;
        self.next_logical += 1;
        self.map.push(Slot::default());
        id
    }

    fn free(&mut self, id: PageId) {
        self.uncache(id);
        self.dirty.remove(&id);
        let index = usize::try_from(id).expect("a page id fits memory");
        let old = std::mem::take(&mut self.map[index]);
        if old.page != 0 {
            self.release(self.header.seq + 1, old.page);
            self.dirty_chunks.insert(index / per_chunk(self.page_size));
        }
        assert!(self.logical_free.insert(id), "page {id} freed twice");
    }

    fn allocated(&self) -> Vec<PageId> {
        (0..self.next_logical)
            .filter(|id| !self.logical_free.contains(id))
            .collect()
    }
}

/// The `EIO` code (Linux and macOS): the device failed the transfer.
const EIO: i32 = 5;

/// Read physical page `page`. `None` when the medium fails it (`EIO`) or
/// the file ends before it: the bytes there are not the page's. Any other
/// error says nothing about the bytes, and fails the read.
async fn read_page<F: LocalStorageFile>(
    file: &BlockFile<F>,
    page: u64,
) -> io::Result<Option<AlignedBuf>> {
    let buf = file.buffer(1)?;
    match file.read_blocks_aligned(page, buf).await {
        Ok(buf) => Ok(Some(buf)),
        Err(error)
            if error.raw_os_error() == Some(EIO)
                || error.kind() == io::ErrorKind::UnexpectedEof =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Read the page at `slot` and check its sum. A page that fails is read once
/// more before the verdict: a read can come back wrong over a disk that is
/// whole (the journal's `read_decoded`). `None` is damage.
async fn read_checked<F: LocalStorageFile>(
    file: &BlockFile<F>,
    slot: Slot,
) -> io::Result<Option<AlignedBuf>> {
    for _ in 0..2 {
        if let Some(buf) = read_page(file, slot.page).await?
            && crc32c::crc32c(buf.as_slice()) == slot.crc
        {
            return Ok(Some(buf));
        }
    }
    Ok(None)
}

/// A little-endian writer over a buffer that is large enough.
struct Writer<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self { out, at: 0 }
    }
    fn bytes(&mut self, bytes: &[u8]) {
        self.out[self.at..self.at + bytes.len()].copy_from_slice(bytes);
        self.at += bytes.len();
    }
    fn u16(&mut self, value: u16) {
        self.bytes(&value.to_le_bytes());
    }
    fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }
}

/// A little-endian reader that returns `None` past the end.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        Some(out)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
    /// A count, bounded by what the bytes left can hold.
    fn len(&mut self) -> Option<usize> {
        let len = usize::try_from(self.u64()?).ok()?;
        (len <= self.bytes.len() - self.at).then_some(len)
    }
    fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::{Header, Record, Slot};
    use crate::tree::RootRef;

    #[test]
    fn a_header_and_a_record_roundtrip() {
        let header = Header {
            seq: 7,
            store: 0xFEED,
            page_size: 4096,
            max_key: 128,
            max_value: 320,
            durable: 41,
            horizon: 12,
            record_len: 99,
            record: vec![Slot { page: 5, crc: 9 }],
        };
        let mut page = vec![0; 4096];
        header.encode(&mut page);
        assert_eq!(Header::decode(&page), Some(header));
        page[100] ^= 1;
        assert_eq!(Header::decode(&page), None, "a torn header is refused");

        let record = Record {
            roots: vec![RootRef {
                start: 3,
                page: 4,
                level: 1,
            }],
            dead: vec![(5, 6)],
            next_logical: 7,
            logical_free: vec![1],
            next_page: 30,
            usable: vec![10, 11],
            pending: vec![(6, 12)],
            map_len: 7,
            chunks: vec![Slot { page: 13, crc: 14 }],
        };
        assert_eq!(Record::decode(&record.encode()), Some(record));
    }
}
