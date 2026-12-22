//! The reserve: a small file of zeros that holds disk space for the moment
//! the disk is full.
//!
//! A full journal frees space when the caller raises the floor, and the
//! journal must be open for that. An open starts a file pair, and so does a
//! commit that rolls, so both need space first. They take it from the
//! reserve ([`release`]) when the disk has none left.
//!
//! The rule that keeps a full journal openable: a creation writes the
//! reserve before the metainfo that makes the directory a journal, and a
//! pair takes a batch only while the reserve is there ([`fill`] runs before
//! a pair's files grow past their headers). An open that finds no reserve
//! therefore finds an active pair with no batch in it, and goes on with that
//! pair, which needs no space.

use std::io;

use moonpool_core::{BlockFile, LocalStorageProvider, OpenOptions};

use crate::format::BLOCK;
use crate::io::{block_buf, write_blocks_durable};

/// The name of the reserve in the journal's directory.
const RESERVE_NAME: &str = "reserve";

/// The bytes the reserve holds: the two headers of a pair, and as much again
/// three times for what the file system writes to create its files.
pub(crate) const RESERVE: usize = 8 * BLOCK;

/// Write the reserve of the journal in `dir`, whole and durable, over what
/// a crash may have left of one.
pub(crate) async fn fill<P: LocalStorageProvider>(provider: &P, dir: &str) -> io::Result<()> {
    let options = OpenOptions::create_write().read(true);
    let file = provider
        .open(&format!("{dir}/{RESERVE_NAME}"), options)
        .await?;
    let file = BlockFile::new(file, BLOCK)?;
    write_blocks_durable(&file, 0, block_buf(RESERVE)).await?;
    provider.sync_dir(dir).await
}

/// Give the space of the reserve back to the disk. Returns whether there
/// was a reserve.
pub(crate) async fn release<P: LocalStorageProvider>(provider: &P, dir: &str) -> io::Result<bool> {
    let path = format!("{dir}/{RESERVE_NAME}");
    if !provider.exists(&path).await? {
        return Ok(false);
    }
    provider.delete(&path).await?;
    provider.sync_dir(dir).await?;
    Ok(true)
}
