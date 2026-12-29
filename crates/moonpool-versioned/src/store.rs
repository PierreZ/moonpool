//! The durable store: the tree over the pager, in one file of a directory.

use std::ops::RangeBounds;

use moonpool_core::{BlockFile, LocalStorageProvider, OpenOptions};

use crate::config::{Config, Limits};
use crate::engine::Engine;
use crate::error::{ApplyError, CommitError, HorizonError, OpenError, ReadError};
use crate::pager::{Header, Pager, Unusable};
use crate::tree::{Page, Tree, TreeState};
use crate::{Batch, CheckError, Version};

/// The file of a store in its directory.
const FILE: &str = "versioned";
/// The name a store is built under before its birth.
const TMP: &str = "versioned.tmp";

/// Names one store. An open checks it, so a directory of another store is
/// refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StoreId(pub u128);

/// What an open found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// The last version the store holds. The caller replays its batches
    /// from the version after it.
    pub durable_version: Version,
    /// The newer header was whole but its record or map was damaged, and
    /// the open took the older one. Versions that the store had called
    /// durable are gone from it; the caller's log still holds them (see
    /// [`VersionedStore::replay_from`]).
    pub fell_back: bool,
}

/// A durable, ordered key-value store that answers reads at any version
/// from its horizon to the last version applied.
///
/// One writer applies batches in increasing version order. A batch is
/// visible at once; [`commit`](Self::commit) makes every applied version
/// durable. The store keeps no log: after an open, the caller replays its
/// batches from [`Recovery::durable_version`] on, and it keeps its log
/// from [`replay_from`](Self::replay_from).
///
/// ```no_run
/// # async fn demo<P: moonpool_core::LocalStorageProvider>(provider: P) -> Result<(), Box<dyn std::error::Error>> {
/// use moonpool_versioned::{Batch, Config, StoreId, VersionedStore};
///
/// let mut store = VersionedStore::create(provider, "kv", StoreId(7), Config::default()).await?;
/// let mut batch = Batch::new();
/// batch.put(b"k".to_vec(), b"one".to_vec());
/// store.apply(1, &batch).await?;
/// let mut batch = Batch::new();
/// batch.put(b"k".to_vec(), b"two".to_vec());
/// store.apply(2, &batch).await?;
/// store.commit().await?;
/// assert_eq!(store.get(b"k", 1).await?, Some(b"one".to_vec()));
/// assert_eq!(store.get(b"k", 2).await?, Some(b"two".to_vec()));
/// # Ok(())
/// # }
/// ```
pub struct VersionedStore<P: LocalStorageProvider> {
    pub(crate) engine: Engine<Pager<P::File>>,
}

impl<P: LocalStorageProvider> std::fmt::Debug for VersionedStore<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VersionedStore")
            .field("applied", &self.applied_version())
            .field("durable", &self.durable_version())
            .field("horizon", &self.horizon())
            .finish_non_exhaustive()
    }
}

impl<P: LocalStorageProvider> VersionedStore<P> {
    /// Create an empty store in `dir` at version 0, durable on return.
    ///
    /// # Errors
    ///
    /// [`OpenError::AlreadyExists`] if a store is there, a configuration
    /// error, or the storage's.
    pub async fn create(
        provider: P,
        dir: &str,
        id: StoreId,
        config: Config,
    ) -> Result<Self, OpenError> {
        Self::build(provider, dir, id, config, None).await
    }

    /// Create a store in `dir` that holds `entries` at `version`, durable on
    /// return: the horizon and the last version are both `version`. This is
    /// how a caller rebuilds a damaged store from a scan of a healthy one at
    /// one version; it then applies the batches after it.
    ///
    /// The whole image stays in memory until it is durable.
    ///
    /// # Errors
    ///
    /// As [`create`](Self::create), and [`OpenError::Entry`] for a version of
    /// 0 or an entry over the limits.
    pub async fn create_at(
        provider: P,
        dir: &str,
        id: StoreId,
        config: Config,
        version: Version,
        entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>,
    ) -> Result<Self, OpenError> {
        let mut batch = Batch::new();
        for (key, value) in entries {
            batch.put(key, value);
        }
        Self::build(provider, dir, id, config, Some((version, batch))).await
    }

    /// Build a store under a temporary name, make it durable, then give it
    /// its name: until the rename is durable there is no store here.
    async fn build(
        provider: P,
        dir: &str,
        id: StoreId,
        config: Config,
        image: Option<(Version, Batch)>,
    ) -> Result<Self, OpenError> {
        let limits = Limits::new(&config)?;
        let path = format!("{dir}/{FILE}");
        provider.create_dir_all(dir).await?;
        if provider.exists(&path).await? {
            return Err(OpenError::AlreadyExists);
        }
        let temporary = format!("{dir}/{TMP}");
        if provider.exists(&temporary).await? {
            provider.delete(&temporary).await?;
        }
        let file = provider
            .open(&temporary, OpenOptions::create_new_write().read(true))
            .await?;
        let file = BlockFile::new(file, limits.page_size)?;
        let pager = Pager::new(file, &limits, config.cache_bytes, id.0);
        let mut engine = Engine::new(Tree::create(pager, limits, 0));
        if let Some((version, batch)) = image {
            engine.apply(version, &batch).await?;
            engine
                .set_horizon(version)
                .map_err(|_| OpenError::Damaged("the horizon of a new image".to_string()))?;
        }
        // Two commits: both headers hold the store from its birth.
        for _ in 0..2 {
            let state = engine.tree.state.clone();
            engine.tree.pages.commit(&state).await?;
        }
        drop(engine);
        provider.rename(&temporary, &path).await?;
        sync_names(&provider, dir).await?;
        match Self::open(provider, dir, id, config).await? {
            Some((store, _)) => Ok(store),
            None => Err(OpenError::Damaged(
                "the store just created is not there".to_string(),
            )),
        }
    }

    /// Open the store in `dir`. `Ok(None)` when there is none.
    ///
    /// The open reads from the device. It takes the newer valid header, and
    /// the older one when the newer one's record or map is damaged
    /// ([`Recovery::fell_back`]).
    ///
    /// # Errors
    ///
    /// [`OpenError::Damaged`] when both headers are bad, or neither one's
    /// state reads back whole; [`OpenError::Mismatch`] for another store or
    /// configuration; the storage's errors.
    pub async fn open(
        provider: P,
        dir: &str,
        id: StoreId,
        config: Config,
    ) -> Result<Option<(Self, Recovery)>, OpenError> {
        let limits = Limits::new(&config)?;
        let path = format!("{dir}/{FILE}");
        if !provider.exists(&path).await? {
            return Ok(None);
        }
        // A crash inside `create` can leave the store named but its name not
        // durable: make it durable now, or a store this open returns could
        // be gone after the next crash, with the caller's batches in it.
        sync_names(&provider, dir).await?;
        let file = provider.open(&path, OpenOptions::read_write()).await?;
        let file = BlockFile::new(file, limits.page_size)?;
        let [a, b] = Pager::headers(&file).await?;
        let mut headers: Vec<Header> = [a, b].into_iter().flatten().collect();
        if headers.is_empty() {
            return Err(OpenError::Damaged("both headers are damaged".to_string()));
        }
        for header in &headers {
            check_header(header, id, &limits)?;
        }
        headers.sort_by_key(|header| std::cmp::Reverse(header.seq));
        let newest = headers[0].seq;
        let mut reasons = Vec::new();
        for (at, header) in headers.iter().enumerate() {
            // The older header serves only as the one just before the
            // newer: any other was left by a lost write, and pages it
            // reaches may be in use again.
            if at > 0 && header.seq + 1 != newest {
                reasons.push(format!(
                    "header {} is not the one before {newest}",
                    header.seq
                ));
                break;
            }
            let older = headers
                .get(at + 1)
                .filter(|older| older.seq + 1 == header.seq)
                .map(|older| older.durable);
            let (record, map) = match Pager::read_state(&file, header).await {
                Ok(found) => found,
                Err(Unusable::Io(error)) => return Err(error.into()),
                Err(Unusable::Damaged(reason)) => {
                    reasons.push(reason);
                    continue;
                }
            };
            if record.roots.is_empty() {
                reasons.push(format!("the record of commit {} has no root", header.seq));
                continue;
            }
            let fell_back = at > 0;
            let pager = Pager::load(
                file,
                config.cache_bytes,
                header.clone(),
                older,
                record.clone(),
                map,
            );
            if fell_back {
                moonpool_assertions::reachable!("versioned: an open fell back to the older header");
                // The newer header reaches pages this state counts as free:
                // erase it before a commit reuses them.
                pager.erase_header(newest % 2).await?;
            }
            let state = TreeState {
                roots: record.roots,
                dead: record.dead.into_iter().collect(),
                applied: header.durable,
                horizon: header.horizon,
            };
            let recovery = Recovery {
                durable_version: header.durable,
                fell_back,
            };
            let engine = Engine::new(Tree::from_state(pager, limits, state));
            return Ok(Some((Self { engine }, recovery)));
        }
        Err(OpenError::Damaged(reasons.join("; ")))
    }

    /// Apply `batch` at `version`: visible to reads at once, durable at the
    /// next [`commit`](Self::commit). An empty batch still moves the
    /// version.
    ///
    /// # Errors
    ///
    /// A version not above the last one, `u64::MAX`, an entry over the
    /// limits (nothing applied); damage or a storage failure (the store is
    /// poisoned).
    pub async fn apply(&mut self, version: Version, batch: &Batch) -> Result<(), ApplyError> {
        self.engine.apply(version, batch).await
    }

    /// Make every applied version durable, and the horizon with them.
    ///
    /// # Errors
    ///
    /// A failed write or sync. The store is then poisoned: open it again.
    pub async fn commit(&mut self) -> Result<(), CommitError> {
        if self.engine.is_poisoned() {
            return Err(CommitError::Poisoned);
        }
        let state = self.engine.tree.state.clone();
        if !self.engine.tree.pages.changed(&state) {
            return Ok(());
        }
        if let Err(error) = self.engine.tree.pages.commit(&state).await {
            self.engine.poison();
            return Err(error.into());
        }
        Ok(())
    }

    /// The value of `key` at `version`.
    ///
    /// # Errors
    ///
    /// A version below the horizon or not applied yet, a damaged page, a
    /// storage failure.
    pub async fn get(
        &mut self,
        key: &[u8],
        version: Version,
    ) -> Result<Option<Vec<u8>>, ReadError> {
        self.engine.get(key, version).await
    }

    /// At most `limit` pairs of `range` at `version`, in key order, and the
    /// key to go on from. Nothing is kept between two calls: each one checks
    /// the horizon again.
    ///
    /// # Errors
    ///
    /// As [`get`](Self::get).
    pub async fn scan<R: RangeBounds<Vec<u8>>>(
        &mut self,
        range: R,
        version: Version,
        limit: usize,
    ) -> Result<Page, ReadError> {
        self.engine.scan(range, version, limit).await
    }

    /// Move the horizon to `version`: the versions below it are no longer
    /// readable, and their space comes back.
    ///
    /// # Errors
    ///
    /// A version below the horizon or above the last one applied.
    pub fn set_horizon(&mut self, version: Version) -> Result<(), HorizonError> {
        self.engine.set_horizon(version)
    }

    /// The last version applied.
    #[must_use]
    pub fn applied_version(&self) -> Version {
        self.engine.applied()
    }

    /// The last version that a commit made durable.
    #[must_use]
    pub fn durable_version(&self) -> Version {
        self.engine.tree.pages.header.durable
    }

    /// The oldest version a read gets an answer for.
    #[must_use]
    pub fn horizon(&self) -> Version {
        self.engine.horizon()
    }

    /// The first version the caller must keep in its log: an open may fall
    /// back to the header before the last one, and then replays from here.
    #[must_use]
    pub fn replay_from(&self) -> Version {
        let pages = &self.engine.tree.pages;
        pages.older_durable.unwrap_or(pages.header.durable) + 1
    }

    /// Check every rule of the tree and of the pager at the readable
    /// versions: for tests and simulation. It reads every page it reaches.
    ///
    /// # Errors
    ///
    /// The first rule broken, or a page that does not read.
    pub async fn check_invariants(&mut self) -> Result<(), CheckError> {
        self.engine.check_invariants().await?;
        self.engine.tree.pages.check().map_err(CheckError::Broken)
    }
}

/// Refuse a header of another store or another configuration.
fn check_header(header: &Header, id: StoreId, limits: &Limits) -> Result<(), OpenError> {
    if header.store != id.0 {
        return Err(OpenError::Mismatch("another store id"));
    }
    if usize::try_from(header.page_size).ok() != Some(limits.page_size) {
        return Err(OpenError::Mismatch("another page size"));
    }
    if usize::try_from(header.max_key).ok() != Some(limits.max_key)
        || usize::try_from(header.max_value).ok() != Some(limits.max_value)
    {
        return Err(OpenError::Mismatch("other entry limits"));
    }
    if header.horizon > header.durable {
        return Err(OpenError::Damaged(format!(
            "header {} has its horizon above its last version",
            header.seq
        )));
    }
    Ok(())
}

/// Every directory whose entries name a component of `dir`, from the root
/// down: `.`, `a`, `a/b` for `a/b/c`; `/`, `/a` for `/a/b`. A name created by
/// `create_dir_all` is lost in a crash unless its parent is synced. The
/// journal's `ancestors_of` (`moonpool-journal/src/journal.rs`).
fn ancestors_of(dir: &str) -> Vec<String> {
    let mut current = if dir.starts_with('/') { "/" } else { "." }.to_string();
    let mut parents = Vec::new();
    for component in dir.split('/').filter(|c| !c.is_empty() && *c != ".") {
        parents.push(current.clone());
        current = match current.as_str() {
            "." => component.to_string(),
            "/" => format!("/{component}"),
            _ => format!("{current}/{component}"),
        };
    }
    parents
}

/// Make every name on the way to `dir`, and the names inside it, durable:
/// the store exists once this returns.
async fn sync_names<P: LocalStorageProvider>(provider: &P, dir: &str) -> std::io::Result<()> {
    for parent in ancestors_of(dir) {
        provider.sync_dir(&parent).await?;
    }
    provider.sync_dir(dir).await
}
