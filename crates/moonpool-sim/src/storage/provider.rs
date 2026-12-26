//! Simulated storage provider implementation.

use super::file::SimStorageFile;
use super::futures::NamespaceFuture;
use super::sim::{NamespaceOp, StorageCompletion};
use crate::sim::WeakSimWorld;
use moonpool_core::{OpenOptions, StorageProvider};
use std::io;
use std::net::IpAddr;
use tracing::instrument;

/// Simulated storage provider for deterministic testing.
///
/// Each provider is scoped to a specific process IP address. Files opened
/// through this provider are tagged with the owner IP, enabling per-process
/// fault injection and storage isolation.
///
/// # Example
///
/// Inside a simulation, take it from
/// [`SimContext::storage`](crate::SimContext::storage). A test that drives
/// a [`SimWorld`](crate::SimWorld) by hand builds one per process:
///
/// ```rust
/// use moonpool_sim::{SimStorageProvider, SimWorld};
///
/// let sim = SimWorld::new();
/// let ip = std::net::IpAddr::from([10, 0, 1, 1]);
/// let _provider = SimStorageProvider::new(sim.downgrade(), ip);
/// // provider.open(...) returns a future the world's events complete.
/// ```
#[derive(Debug, Clone)]
pub struct SimStorageProvider {
    sim: WeakSimWorld,
    /// IP address of the process that owns files opened through this provider.
    owner_ip: IpAddr,
}

impl SimStorageProvider {
    /// Create a new simulated storage provider scoped to a process IP.
    #[must_use]
    pub fn new(sim: WeakSimWorld, owner_ip: IpAddr) -> Self {
        Self { sim, owner_ip }
    }

    /// Weigh where random faults land on this process's disk: the sectors a
    /// [`FaultFocus`](super::FaultFocus) names get its weights, every other
    /// one its background weight. Replaces any focus the disk had; a wipe of
    /// this process's storage clears it. A harness that knows its on-disk
    /// layout calls this to aim the configured fault families at the bytes
    /// that matter.
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down.
    pub fn focus_faults(&self, focus: super::FaultFocus) -> io::Result<()> {
        self.sim()?.set_fault_focus(self.owner_ip, focus);
        Ok(())
    }

    /// The copy of each record on this process's disk
    /// ([`SimWorld::record_copies`](crate::SimWorld::record_copies)).
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down.
    pub fn record_copies(&self) -> io::Result<Vec<super::RecordCopy>> {
        Ok(self.sim()?.record_copies(self.owner_ip))
    }

    /// The record whose key is on the byte at `offset` of this process's
    /// file at `path` ([`SimWorld::record_at`](crate::SimWorld::record_at)).
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down or the file is not
    /// there.
    pub fn record_at(&self, path: &str, offset: u64) -> io::Result<Option<(String, u64)>> {
        self.sim()?
            .record_at(self.owner_ip, path, offset)
            .map_err(io::Error::from)
    }

    /// The damage this process's disk shows, in records
    /// ([`SimWorld::record_damage`](crate::SimWorld::record_damage)).
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down.
    pub fn record_damage(&self) -> io::Result<super::RecordDamage> {
        Ok(self.sim()?.record_damage(self.owner_ip))
    }

    /// Whether a read of `bytes` of this process's file at `path` surely
    /// shows damage ([`SimWorld::reads_wrong`](crate::SimWorld::reads_wrong)).
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down.
    pub fn reads_wrong(&self, path: &str, bytes: &std::ops::Range<u64>) -> io::Result<bool> {
        Ok(self.sim()?.reads_wrong(self.owner_ip, path, bytes))
    }

    /// Remove this process's fault focus.
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down.
    pub fn clear_fault_focus(&self) -> io::Result<()> {
        self.sim()?.clear_fault_focus(self.owner_ip);
        Ok(())
    }

    /// Durably damage `bytes` of this process's file at `path`, unless the
    /// fault engine refuses it (see
    /// [`SimWorld::corrupt_process_file_bytes_gated`](crate::SimWorld::corrupt_process_file_bytes_gated)).
    /// The in-process twin of
    /// [`FaultContext::corrupt_bytes`](crate::FaultContext::corrupt_bytes):
    /// a harness that aims damage from inside a process places it where
    /// the simulator sees it. Returns whether the bytes changed. Takes no
    /// simulated time and draws no randomness.
    ///
    /// # Errors
    ///
    /// An I/O error if the simulation has shut down, there is no file at
    /// `path`, or `bytes` reach past its durable end.
    pub fn corrupt_bytes(&self, path: &str, bytes: std::ops::Range<u64>) -> io::Result<bool> {
        self.sim()?
            .corrupt_process_file_bytes_gated(self.owner_ip, path, bytes)
            .map_err(io::Error::from)
    }

    /// Durably damage `bytes` of this process's file at `path` without
    /// asking the fault engine: damage a scenario places on purpose past
    /// what a shard must keep (see
    /// [`SimWorld::corrupt_process_file_bytes`](crate::SimWorld::corrupt_process_file_bytes)).
    /// The engine still reads it off the disk, so it judges every later
    /// fault with that copy lost. A group that takes no damage does not
    /// stop it.
    /// Takes no simulated time and draws no randomness.
    ///
    /// # Errors
    ///
    /// As [`corrupt_bytes`](Self::corrupt_bytes).
    pub fn corrupt_bytes_unjudged(
        &self,
        path: &str,
        bytes: std::ops::Range<u64>,
    ) -> io::Result<()> {
        self.sim()?
            .corrupt_process_file_bytes(self.owner_ip, path, bytes)
            .map_err(io::Error::from)
    }

    /// Run one namespace operation through the disk queue.
    fn namespace(&self, op: NamespaceOp) -> NamespaceFuture {
        NamespaceFuture::new(self.sim.clone(), self.owner_ip, op)
    }

    /// Run one namespace operation that answers with no value.
    async fn namespace_unit(&self, op: NamespaceOp) -> io::Result<()> {
        match self.namespace(op).await? {
            StorageCompletion::Unit => Ok(()),
            _ => Err(io::Error::other("namespace operation returned a value")),
        }
    }

    /// Upgrade the weak simulation handle, mapping a dropped simulation to an
    /// I/O error so storage operations can propagate it with `?`.
    fn sim(&self) -> io::Result<crate::sim::SimWorld> {
        self.sim
            .upgrade()
            .map_err(|_| io::Error::other("simulation shutdown"))
    }
}

impl StorageProvider for SimStorageProvider {
    type File = SimStorageFile;

    async fn open(&self, path: &str, options: OpenOptions) -> io::Result<Self::File> {
        let op = NamespaceOp::Open {
            path: path.to_string(),
            options,
        };
        let StorageCompletion::Opened(handle_id) = self.namespace(op).await? else {
            return Err(io::Error::other("open returned no handle"));
        };
        let sim = self.sim()?;
        let constraints = sim.handle_constraints(handle_id)?;
        let direct_io = sim.handle_is_direct_io(handle_id)?;

        Ok(SimStorageFile::new(
            self.sim.clone(),
            handle_id,
            constraints,
            direct_io,
        ))
    }

    fn exists(&self, path: &str) -> impl Future<Output = io::Result<bool>> + Send {
        std::future::ready(
            self.sim()
                .and_then(|sim| sim.file_exists(self.owner_ip, path).map_err(Into::into)),
        )
    }

    async fn delete(&self, path: &str) -> io::Result<()> {
        self.namespace_unit(NamespaceOp::Delete {
            path: path.to_string(),
        })
        .await
    }

    async fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.namespace_unit(NamespaceOp::Rename {
            from: from.to_string(),
            to: to.to_string(),
        })
        .await
    }

    #[instrument(skip(self))]
    async fn create_dir_all(&self, path: &str) -> io::Result<()> {
        self.namespace_unit(NamespaceOp::CreateDirAll {
            path: path.to_string(),
        })
        .await
    }

    fn list_dir(&self, path: &str) -> impl Future<Output = io::Result<Vec<String>>> + Send {
        std::future::ready(
            self.sim()
                .and_then(|sim| sim.list_dir(path, self.owner_ip).map_err(Into::into)),
        )
    }

    async fn sync_dir(&self, path: &str) -> io::Result<()> {
        self.namespace_unit(NamespaceOp::SyncDir {
            path: path.to_string(),
        })
        .await
    }
}
