//! The file of a Unix socket on the disk of its process: what a directory sync,
//! a crash and a wipe do to it.
//!
//! The sockets themselves are in `tests/network/unix.rs`.

use crate::test_ip;
use moonpool_core::{OpenOptions, StorageProvider, UnixSocketProvider};
use moonpool_sim::{SimWorld, StorageConfiguration, StorageError};
use std::io::ErrorKind;

/// A disk whose crashes lose each unsynced name with this probability.
fn name_loss(probability: f64) -> StorageConfiguration {
    let mut config = StorageConfiguration::fast_local();
    config.unsynced_dir_entry_loss_probability = probability;
    config
}

fn losing_names(seed: u64, probability: f64) -> SimWorld {
    let mut sim = SimWorld::new_with_seed(seed);
    sim.set_storage_config(name_loss(probability));
    sim
}

/// One act of the program on its disk.
#[derive(Debug, Clone, Copy)]
enum Act {
    /// Bind a socket to the path, and close it.
    Bind(&'static str),
    Delete(&'static str),
    Rename(&'static str, &'static str),
    /// Make an empty file.
    Create(&'static str),
    SyncDir,
}

fn act(sim: &mut SimWorld, acts: &'static [Act]) {
    let (network, disk) = (
        sim.network_provider(test_ip()),
        sim.storage_provider(test_ip()),
    );
    sim.block_on(7, async move {
        for act in acts {
            let done = match *act {
                Act::Bind(path) => network.bind_unix(path).await.map(drop),
                Act::Delete(path) => disk.delete(path).await,
                Act::Rename(from, to) => disk.rename(from, to).await,
                Act::Create(path) => {
                    let options = OpenOptions::create_new_write();
                    disk.open(path, options).await.map(drop)
                }
                Act::SyncDir => disk.sync_dir(".").await,
            };
            done.unwrap_or_else(|error| panic!("{act:?}: {error}"));
        }
    });
}

/// What a connect to each path answers when nobody listens there.
fn answers(sim: &mut SimWorld, paths: [&'static str; 2]) -> [ErrorKind; 2] {
    let network = sim.network_provider(test_ip());
    sim.block_on(7, async move {
        let mut answers = [ErrorKind::Other; 2];
        for (path, answer) in paths.into_iter().zip(&mut answers) {
            *answer = network
                .connect_unix(path)
                .await
                .expect_err("nobody listens")
                .kind();
        }
        answers
    })
}

/// A bind and a delete are changes of the directory. A crash can undo each one
/// until a directory sync, so a restarted program also finds the file that it
/// had deleted.
#[test]
fn a_crash_undoes_what_no_directory_sync_covered() {
    use Act::{Bind, Create, Delete, Rename, SyncDir};
    let (gone, stale) = (ErrorKind::NotFound, ErrorKind::ConnectionRefused);
    let cases: [(&[Act], _); 5] = [
        (&[Bind("a")], gone),
        (&[Bind("a"), SyncDir], stale),
        (&[Bind("a"), SyncDir, Delete("a")], stale),
        (&[Bind("a"), SyncDir, Delete("a"), SyncDir], gone),
        // The file that took its place is gone, and the socket is back.
        (&[Bind("a"), SyncDir, Create("b"), Rename("b", "a")], stale),
    ];
    for (acts, expected) in cases {
        let mut sim = losing_names(7, 1.0);
        act(&mut sim, acts);
        sim.simulate_crash_for_process(test_ip(), true);
        assert_eq!(answers(&mut sim, ["a", "b"]), [expected, gone], "{acts:?}");
    }
}

/// A crash keeps a rename whole or loses it whole. What it leaves is on the
/// disk, so the next crash takes nothing more.
#[test]
fn a_renamed_socket_keeps_one_name() {
    let mut names = Vec::new();
    for seed in 0..64 {
        let mut sim = losing_names(seed, 0.5);
        act(
            &mut sim,
            &[Act::Bind("a"), Act::SyncDir, Act::Rename("a", "b")],
        );
        sim.simulate_crash_for_process(test_ip(), true);
        let left = answers(&mut sim, ["a", "b"]);
        sim.set_storage_config(name_loss(1.0));
        sim.simulate_crash_for_process(test_ip(), true);
        assert_eq!(answers(&mut sim, ["a", "b"]), left, "seed {seed}");
        names.push(left);
    }
    let (gone, stale) = (ErrorKind::NotFound, ErrorKind::ConnectionRefused);
    let (old, new) = ([stale, gone], [gone, stale]);
    assert!(names.iter().all(|name| [old, new].contains(name)));
    assert!(names.contains(&old) && names.contains(&new));
}

#[test]
fn a_wipe_takes_the_files_of_sockets() {
    let mut sim = losing_names(7, 0.0);
    act(&mut sim, &[Act::Bind("a"), Act::SyncDir]);
    sim.wipe_storage_for_process(test_ip());
    assert_eq!(answers(&mut sim, ["a", "b"]), [ErrorKind::NotFound; 2]);
    act(&mut sim, &[Act::Bind("a")]);
}

/// It has no byte that a fault could damage.
#[test]
fn the_file_of_a_socket_holds_no_bytes() {
    let mut sim = losing_names(7, 0.0);
    act(&mut sim, &[Act::Bind("a")]);
    for refused in [
        sim.corrupt_process_file_bytes(test_ip(), "a", 0..1),
        sim.corrupt_durable_out_of_band("a", 0),
    ] {
        assert!(
            matches!(refused, Err(StorageError::NotFound { .. })),
            "{refused:?}"
        );
    }
}
