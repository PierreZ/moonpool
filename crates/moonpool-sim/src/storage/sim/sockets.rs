//! The files of Unix sockets, which a bind makes on the disk of its process.
//!
//! Such a file is a name with no bytes. A delete, a rename, a directory sync, a
//! crash and a wipe do to it what they do to the name of any file, so a crash
//! can also lose it, or bring a deleted one back. It costs no copy of a shard:
//! the program loses nothing with it, and makes it again at its next bind. The
//! engine of the network knows who listens behind it.

use std::net::IpAddr;

use super::{FileId, engine::StorageEngine};
use crate::storage::StorageError;

impl StorageEngine {
    /// Make the file of a new socket at `path`.
    ///
    /// It takes effect at once, as `bind(2)` does in the cached namespace. The
    /// provider waits out the latency of the bind before.
    ///
    /// # Errors
    ///
    /// [`StorageError::AlreadyExists`] when anything is at `path`, also the file
    /// of a socket that nobody listens behind any more.
    pub(crate) fn bind_socket(
        &mut self,
        owner_ip: IpAddr,
        path: &str,
    ) -> Result<FileId, StorageError> {
        let (path, _) = self.resolve_path(owner_ip, path, false)?;
        let name = (owner_ip, path);
        if self.is_directory(owner_ip, &name.1) || self.state.path_to_file.contains_key(&name) {
            return Err(StorageError::AlreadyExists { path: name.1 });
        }
        let file_id = self.state.next_file();
        self.state.sockets.insert(file_id, owner_ip);
        self.state.path_to_file.insert(name, file_id);
        Ok(file_id)
    }

    /// The file at `path`, whatever it is, or `None` for a directory: whom a
    /// connect asks for.
    pub(crate) fn file_at(
        &self,
        owner_ip: IpAddr,
        path: &str,
    ) -> Result<Option<FileId>, StorageError> {
        let (path, _) = self.resolve_path(owner_ip, path, false)?;
        if self.is_directory(owner_ip, &path) {
            return Ok(None);
        }
        let name = (owner_ip, path);
        match self.state.path_to_file.get(&name) {
            Some(file_id) => Ok(Some(*file_id)),
            None => Err(StorageError::NotFound { path: name.1 }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use crate::{SimWorld, StorageConfiguration, StorageProvider};

    /// A socket is forgotten with the last name of its file, whatever took it.
    #[test]
    fn nothing_is_left_of_a_socket_without_a_name() {
        let owner = IpAddr::from([10, 0, 1, 1]);
        for end in ["delete", "crash", "wipe"] {
            let mut sim = SimWorld::new();
            sim.set_storage_config(StorageConfiguration {
                unsynced_dir_entry_loss_probability: 1.0,
                ..StorageConfiguration::fast_local()
            });
            sim.bind_unix(owner, "socket", owner).expect("bind");
            match end {
                "delete" => {
                    let disk = sim.storage_provider(owner);
                    let deleted = sim.block_on(1, async move { disk.delete("socket").await });
                    deleted.expect("delete");
                }
                "crash" => sim.simulate_crash_for_process(owner, true),
                _ => sim.wipe_storage_for_process(owner),
            }
            assert!(sim.inner.read().storage.state.sockets.is_empty(), "{end}");
        }
    }
}
