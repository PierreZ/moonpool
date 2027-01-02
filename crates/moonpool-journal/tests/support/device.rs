//! A device that lies: files of the real file system on which one read gives
//! wrong bytes, or one write lands in another place, with success reported.
//! The page cache does not know about the write: it holds what was meant.

use std::cell::{Cell, RefCell};
use std::io;
use std::rc::Rc;

use moonpool_core::{
    AlignedBuf, DirectIo, IoConstraints, LocalStorageFile, LocalStorageProvider, OpenOptions,
    TokioStorageProvider,
};
use moonpool_journal::BLOCK;

/// The bytes a wrong read gives.
#[derive(Clone, Copy, Debug)]
pub enum Wrong {
    Garbage,
    Zeros,
    /// Garbage in the last block only.
    LastBlock,
}

/// Counts the reads and answers the one numbered `target` wrong.
#[derive(Clone)]
pub struct Reads {
    pub count: Rc<Cell<u64>>,
    pub target: u64,
    pub wrong: Wrong,
}

impl Reads {
    fn serve(&self, buf: &mut [u8]) {
        let number = self.count.get();
        self.count.set(number + 1);
        if number == self.target {
            match self.wrong {
                Wrong::Garbage => buf.iter_mut().for_each(|byte| *byte ^= 0x5A),
                Wrong::Zeros => buf.fill(0),
                Wrong::LastBlock => {
                    let from = buf.len().saturating_sub(BLOCK);
                    buf[from..].iter_mut().for_each(|byte| *byte ^= 0x5A);
                }
            }
        }
    }
}

/// What the device does with a write that it reports as done.
#[derive(Clone, Copy, Debug)]
pub enum Miswrite {
    /// The bytes land at this offset of the file, and not at their own.
    At(u64),
    /// The bytes land nowhere.
    Nowhere,
}

/// How the system serves the files whose writes are counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cache {
    /// Direct I/O on request, and a page cache that ignores every advice to
    /// drop a page: only a direct read sees the device.
    Kept,
    /// No direct I/O, and a page cache that drops its pages on request.
    Dropped,
    /// Direct I/O on request, in transfers of [`COARSE`] bytes, and a page
    /// cache that drops its pages on request.
    Coarse,
}

/// The alignment of the direct I/O of [`Cache::Coarse`].
const COARSE: usize = 8192;

/// The offset and the bytes of one write in the page cache.
pub type Cached = (u64, Vec<u8>);

/// Counts the writes to the files named `name`, and miswrites the one
/// numbered `target`.
#[derive(Clone)]
pub struct Writes {
    pub name: &'static str,
    pub count: Rc<Cell<u64>>,
    pub target: u64,
    pub wrong: Miswrite,
    /// Every write from `target` on goes wrong, not that one only.
    pub always: bool,
    pub cache: Cache,
    /// The writes that the page cache still holds, oldest first.
    pub cached: Rc<RefCell<Vec<Cached>>>,
}

impl Writes {
    /// Where the next write, meant for `offset`, lands: `None` for nowhere.
    fn land(&self, offset: u64) -> Option<u64> {
        let number = self.count.get();
        self.count.set(number + 1);
        match self.wrong {
            _ if number < self.target => Some(offset),
            _ if number > self.target && !self.always => Some(offset),
            Miswrite::At(elsewhere) => Some(elsewhere),
            Miswrite::Nowhere => None,
        }
    }

    /// Lay what the page cache holds over the bytes that the device gave
    /// for a read at `offset`.
    fn serve_cached(&self, offset: u64, buf: &mut [u8]) {
        for (at, bytes) in self.cached.borrow().iter() {
            for (byte, position) in bytes.iter().zip(*at..) {
                let index = position.checked_sub(offset);
                let index = index.and_then(|index| usize::try_from(index).ok());
                if let Some(served) = index.and_then(|index| buf.get_mut(index)) {
                    *served = *byte;
                }
            }
        }
    }
}

/// A block that the device cannot read, in the files whose name ends with
/// `name`: each read that touches it fails, from the read numbered `from`
/// of [`Reads`] up to the one numbered `until` (the block goes bad between
/// two reads, and can read again).
#[derive(Clone)]
pub struct BadBlock {
    pub name: &'static str,
    /// Its number in the file. `u64::MAX` for none.
    pub block: Rc<Cell<u64>>,
    pub from: u64,
    pub until: u64,
}

/// The faults of a device: at most one wrong read, one bad block and one wrong
/// write.
#[derive(Clone, Default)]
pub struct Faults {
    pub reads: Option<Reads>,
    pub bad: Option<BadBlock>,
    pub writes: Option<Writes>,
}

impl Faults {
    fn serve(&self, buf: &mut [u8]) {
        if let Some(reads) = &self.reads {
            reads.serve(buf);
        }
    }
}

/// `TokioStorageProvider` on a device with these faults.
#[derive(Clone)]
pub struct FaultyProvider {
    pub inner: TokioStorageProvider,
    pub faults: Faults,
}

pub struct FaultyFile {
    inner: <TokioStorageProvider as LocalStorageProvider>::File,
    faults: Faults,
    /// The handle asked for direct I/O, and the device of [`Writes`] has it.
    direct: bool,
}

impl FaultyFile {
    /// Where a write of `buf` at `offset` lands: `None` for nowhere. A
    /// buffered write leaves its bytes in the page cache.
    fn land(&self, offset: u64, buf: &[u8]) -> Option<u64> {
        let Some(writes) = &self.faults.writes else {
            return Some(offset);
        };
        if !self.direct {
            writes.cached.borrow_mut().push((offset, buf.to_vec()));
        }
        writes.land(offset)
    }

    /// Fails a read of `len` bytes at `offset` that touches the bad block. The
    /// call counts as each other one.
    fn check(&self, offset: u64, len: usize) -> io::Result<()> {
        let Some(bad) = &self.faults.bad else {
            return Ok(());
        };
        let block = BLOCK as u64;
        let touched = offset / block..(offset + len as u64).div_ceil(block);
        let read = self
            .faults
            .reads
            .as_ref()
            .map_or(0, |reads| reads.count.get());
        if touched.contains(&bad.block.get()) && (bad.from..bad.until).contains(&read) {
            self.faults.serve(&mut []);
            return Err(io::Error::from_raw_os_error(5));
        }
        Ok(())
    }

    /// What a read at `offset` gives, from the bytes of the device.
    fn serve(&self, offset: u64, buf: &mut [u8]) {
        self.faults.serve(buf);
        if let Some(writes) = self.faults.writes.as_ref().filter(|_| !self.direct) {
            writes.serve_cached(offset, buf);
        }
    }
}

impl LocalStorageProvider for FaultyProvider {
    type File = FaultyFile;

    async fn open(&self, path: &str, options: OpenOptions) -> io::Result<FaultyFile> {
        let mut faults = self.faults.clone();
        faults.writes = faults.writes.filter(|writes| path.ends_with(writes.name));
        faults.bad = faults.bad.filter(|bad| path.ends_with(bad.name));
        let asked = options.requested_direct_io() != DirectIo::Disabled;
        let has_direct = |writes: &Writes| writes.cache != Cache::Dropped;
        Ok(FaultyFile {
            inner: LocalStorageProvider::open(&self.inner, path, options).await?,
            direct: asked && faults.writes.as_ref().is_some_and(has_direct),
            faults,
        })
    }

    async fn exists(&self, path: &str) -> io::Result<bool> {
        LocalStorageProvider::exists(&self.inner, path).await
    }

    async fn delete(&self, path: &str) -> io::Result<()> {
        LocalStorageProvider::delete(&self.inner, path).await
    }

    async fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        LocalStorageProvider::rename(&self.inner, from, to).await
    }

    async fn create_dir_all(&self, path: &str) -> io::Result<()> {
        LocalStorageProvider::create_dir_all(&self.inner, path).await
    }

    async fn list_dir(&self, path: &str) -> io::Result<Vec<String>> {
        LocalStorageProvider::list_dir(&self.inner, path).await
    }

    async fn sync_dir(&self, path: &str) -> io::Result<()> {
        LocalStorageProvider::sync_dir(&self.inner, path).await
    }
}

impl LocalStorageFile for FaultyFile {
    async fn sync_all(&self) -> io::Result<()> {
        LocalStorageFile::sync_all(&self.inner).await
    }

    async fn sync_data(&self) -> io::Result<()> {
        LocalStorageFile::sync_data(&self.inner).await
    }

    fn constraints(&self) -> IoConstraints {
        let coarse = |writes: &Writes| writes.cache == Cache::Coarse;
        if self.direct && self.faults.writes.as_ref().is_some_and(coarse) {
            return IoConstraints::uniform(COARSE);
        }
        LocalStorageFile::constraints(&self.inner)
    }

    fn is_direct_io(&self) -> bool {
        LocalStorageFile::is_direct_io(&self.inner)
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.check(offset, buf.len())?;
        let read = LocalStorageFile::read_at(&self.inner, offset, buf).await?;
        self.serve(offset, &mut buf[..read]);
        Ok(read)
    }

    async fn read_at_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        self.check(offset, buf.len())?;
        let (read, mut buf) = LocalStorageFile::read_at_aligned(&self.inner, offset, buf).await?;
        self.serve(offset, &mut buf.as_mut_slice()[..read]);
        Ok((read, buf))
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        match self.land(offset, buf) {
            Some(at) => LocalStorageFile::write_at(&self.inner, at, buf).await,
            None => Ok(buf.len()),
        }
    }

    async fn write_at_durable(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        match self.land(offset, buf) {
            Some(at) => LocalStorageFile::write_at_durable(&self.inner, at, buf).await,
            None => Ok(buf.len()),
        }
    }

    async fn write_at_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        match self.land(offset, buf.as_slice()) {
            Some(at) => LocalStorageFile::write_at_aligned(&self.inner, at, buf).await,
            None => Ok((buf.len(), buf)),
        }
    }

    async fn write_at_durable_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        match self.land(offset, buf.as_slice()) {
            Some(at) => LocalStorageFile::write_at_durable_aligned(&self.inner, at, buf).await,
            None => Ok((buf.len(), buf)),
        }
    }

    async fn size(&self) -> io::Result<u64> {
        LocalStorageFile::size(&self.inner).await
    }

    async fn set_len(&self, size: u64) -> io::Result<()> {
        LocalStorageFile::set_len(&self.inner, size).await
    }

    async fn allocate(&self, len: u64) -> io::Result<()> {
        LocalStorageFile::allocate(&self.inner, len).await
    }

    async fn drop_cache(&self) -> io::Result<()> {
        if let Some(writes) = &self.faults.writes
            && writes.cache != Cache::Kept
        {
            writes.cached.borrow_mut().clear();
        }
        LocalStorageFile::drop_cache(&self.inner).await
    }
}
