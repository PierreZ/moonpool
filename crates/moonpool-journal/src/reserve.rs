//! The reserve: a small file of filler that holds disk space for the moment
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

use moonpool_core::{BlockFile, LocalStorageFile, LocalStorageProvider, OpenOptions};

use crate::format::{BLOCK, u64_of};
use crate::io::{block_buf, is_full, read_bytes, read_from_device, write_blocks_durable};

/// The name of the reserve in the journal's directory.
const RESERVE_NAME: &str = "reserve";

/// The bytes the reserve holds: the two headers of a pair, and as much again
/// three times for what the file system writes to create its files.
pub(crate) const RESERVE: usize = 8 * BLOCK;

/// The byte that fills the reserve. Not zero: a write that the device lost
/// reads as zeros, and must not pass for a whole reserve.
const FILLER: u8 = 0xA5;

/// Open the reserve of the journal in `dir`, and create it when it is not
/// there. The space of one that is there stays with it: a full disk may not
/// give it back.
async fn open<P: LocalStorageProvider>(provider: &P, dir: &str) -> io::Result<BlockFile<P::File>> {
    let options = OpenOptions::read_write().create(true);
    let file = provider
        .open(&format!("{dir}/{RESERVE_NAME}"), options)
        .await?;
    BlockFile::new(file, BLOCK)
}

/// Write the reserve of the journal in `dir`, durable: over what a crash or
/// a fault may have left of one.
pub(crate) async fn fill<P: LocalStorageProvider>(provider: &P, dir: &str) -> io::Result<()> {
    write(&open(provider, dir).await?).await?;
    provider.sync_dir(dir).await
}

/// Whether the device holds the whole reserve.
async fn is_whole<F: LocalStorageFile>(file: &BlockFile<F>) -> io::Result<bool> {
    if file.get_ref().size().await? < u64_of(RESERVE) {
        return Ok(false);
    }
    read_from_device(file).await?;
    let held = read_bytes(file, 0, RESERVE).await?;
    Ok(held.iter().all(|byte| *byte == FILLER))
}

async fn write<F: LocalStorageFile>(file: &BlockFile<F>) -> io::Result<()> {
    let mut filler = block_buf(RESERVE);
    filler.as_mut_slice().fill(FILLER);
    write_blocks_durable(file, 0, filler).await?;
    Ok(())
}

/// Check the reserve of the journal in `dir`, when there is one, and write
/// it again when it is damaged. A part of one, that a full disk stopped,
/// holds too little space to be of use: it goes when it cannot be completed.
/// Returns whether it was damaged.
pub(crate) async fn scrub<P: LocalStorageProvider>(provider: &P, dir: &str) -> io::Result<bool> {
    if !provider.exists(&format!("{dir}/{RESERVE_NAME}")).await? {
        return Ok(false);
    }
    let file = open(provider, dir).await?;
    if is_whole(&file).await? {
        return Ok(false);
    }
    match write(&file).await {
        Err(error) if is_full(&error) => release(provider, dir).await,
        written => written.map(|()| true),
    }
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
