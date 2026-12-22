//! One wrong read over a disk that is whole: the journal reads again before
//! it calls anything damaged.
//!
//! The device answers one read of an open, a replay and a scrub with wrong bytes and
//! reports success, as a misdirected read does. The test does this for every
//! read in turn, with bytes that are garbage and with zeros, the bytes of a
//! place that was never written.

use std::cell::Cell;
use std::io;
use std::path::Path;
use std::rc::Rc;

use moonpool_core::{
    AlignedBuf, IoConstraints, LocalStorageFile, LocalStorageProvider, OpenOptions,
    TokioStorageProvider,
};
use moonpool_journal::{Batch, ID_SIZE, Journal, JournalConfig, JournalId, Recovery};

const JOURNAL: JournalId = JournalId(7);

/// The bytes a wrong read gives.
#[derive(Clone, Copy, Debug)]
enum Wrong {
    Garbage,
    Zeros,
}

/// Counts the reads and answers the one numbered `target` wrong.
#[derive(Clone)]
struct Reads {
    count: Rc<Cell<u64>>,
    target: u64,
    wrong: Wrong,
}

impl Reads {
    fn serve(&self, buf: &mut [u8]) {
        let number = self.count.get();
        self.count.set(number + 1);
        if number == self.target {
            match self.wrong {
                Wrong::Garbage => buf.iter_mut().for_each(|byte| *byte ^= 0x5A),
                Wrong::Zeros => buf.fill(0),
            }
        }
    }
}

/// `TokioStorageProvider` with one wrong read.
#[derive(Clone)]
struct Misreads {
    inner: TokioStorageProvider,
    reads: Reads,
}

struct MisreadFile {
    inner: <TokioStorageProvider as LocalStorageProvider>::File,
    reads: Reads,
}

impl LocalStorageProvider for Misreads {
    type File = MisreadFile;

    async fn open(&self, path: &str, options: OpenOptions) -> io::Result<MisreadFile> {
        Ok(MisreadFile {
            inner: LocalStorageProvider::open(&self.inner, path, options).await?,
            reads: self.reads.clone(),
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

impl LocalStorageFile for MisreadFile {
    async fn sync_all(&self) -> io::Result<()> {
        LocalStorageFile::sync_all(&self.inner).await
    }

    async fn sync_data(&self) -> io::Result<()> {
        LocalStorageFile::sync_data(&self.inner).await
    }

    fn constraints(&self) -> IoConstraints {
        LocalStorageFile::constraints(&self.inner)
    }

    fn is_direct_io(&self) -> bool {
        LocalStorageFile::is_direct_io(&self.inner)
    }

    async fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let read = LocalStorageFile::read_at(&self.inner, offset, buf).await?;
        self.reads.serve(&mut buf[..read]);
        Ok(read)
    }

    async fn read_at_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        let (read, mut buf) = LocalStorageFile::read_at_aligned(&self.inner, offset, buf).await?;
        self.reads.serve(&mut buf.as_mut_slice()[..read]);
        Ok((read, buf))
    }

    async fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        LocalStorageFile::write_at(&self.inner, offset, buf).await
    }

    async fn write_at_durable(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        LocalStorageFile::write_at_durable(&self.inner, offset, buf).await
    }

    async fn write_at_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        LocalStorageFile::write_at_aligned(&self.inner, offset, buf).await
    }

    async fn write_at_durable_aligned(
        &self,
        offset: u64,
        buf: AlignedBuf,
    ) -> io::Result<(usize, AlignedBuf)> {
        LocalStorageFile::write_at_durable_aligned(&self.inner, offset, buf).await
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
        LocalStorageFile::drop_cache(&self.inner).await
    }
}

/// The keys of the journal under test: short ones and long ones.
fn keys() -> Vec<Vec<u8>> {
    (0..12_u8)
        .map(|index| {
            let len = if index % 3 == 0 { 100 } else { 8 };
            let mut key = vec![b'k'; len];
            key[0] = index;
            key
        })
        .collect()
}

fn payload(key: &[u8]) -> Vec<u8> {
    vec![key[0] ^ 0xC3; 3_000 + usize::from(key[0])]
}

/// Fill a journal of several pairs in `dir`, one batch for each key.
async fn fill(dir: &str) {
    let mut journal = Journal::<_, Vec<u8>>::create(
        TokioStorageProvider::new(),
        dir,
        JOURNAL,
        JournalConfig::small(),
        b"meta",
    )
    .await
    .expect("create");
    for key in keys() {
        let mut batch = Batch::new();
        batch.put(key.clone(), 0, [key[0]; ID_SIZE], payload(&key));
        journal.commit(batch).await.expect("commit");
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy");
    for entry in std::fs::read_dir(from).expect("list") {
        let entry = entry.expect("entry");
        std::fs::copy(entry.path(), to.join(entry.file_name())).expect("copy");
    }
}

/// Open the journal in `dir`, read every key and scrub it once, with one
/// wrong read. Returns what the open says and how many reads were made.
async fn open_and_read(dir: &str, target: u64, wrong: Wrong) -> (Recovery<Vec<u8>>, u64) {
    let reads = Reads {
        count: Rc::default(),
        target,
        wrong,
    };
    let provider = Misreads {
        inner: TokioStorageProvider::new(),
        reads: reads.clone(),
    };
    let case = format!("read {target} gives {wrong:?}");
    let (mut journal, recovery) =
        Journal::<_, Vec<u8>>::open(provider, dir, JOURNAL, JournalConfig::small())
            .await
            .unwrap_or_else(|error| panic!("{case}: refused: {error}"))
            .expect("the journal exists");
    for key in keys() {
        let entry = journal.read(&key).await;
        let entry = entry.unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(entry.payload, payload(&key), "{case}");
    }
    loop {
        let found = journal.scrub(1 << 20).await;
        let found = found.unwrap_or_else(|error| panic!("{case}: scrub: {error}"));
        assert!(found.damaged.is_empty(), "{case}: {found:?}");
        assert_eq!(found.stale, 0, "{case}: {found:?}");
        if found.pass_done {
            break;
        }
    }
    (recovery, reads.count.get())
}

#[test]
fn one_wrong_read_is_no_damage() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("journal-misread-{}", std::process::id()));
        let whole = root.join("whole");
        std::fs::create_dir_all(&whole).expect("dir");
        fill(whole.to_str().expect("UTF-8")).await;
        let mut total = 1;
        for wrong in [Wrong::Garbage, Wrong::Zeros] {
            let mut target = 0;
            while target < total {
                let dir = root.join(format!("{wrong:?}-{target}"));
                copy_dir(&whole, &dir);
                let (recovery, reads) =
                    open_and_read(dir.to_str().expect("UTF-8"), target, wrong).await;
                let case = format!("read {target} gives {wrong:?}: {recovery:?}");
                assert!(recovery.corrupt.is_empty(), "{case}");
                assert_eq!(recovery.headers_damaged, 0, "{case}");
                assert!(!recovery.meta_repaired, "{case}");
                assert_eq!(recovery.last_batch, 12, "{case}");
                total = total.max(reads);
                std::fs::remove_dir_all(&dir).expect("remove the copy");
                target += 1;
            }
        }
        std::fs::remove_dir_all(&root).expect("remove");
        assert!(
            total > 20,
            "the open, the replay and the scrub made {total} reads"
        );
    });
}
