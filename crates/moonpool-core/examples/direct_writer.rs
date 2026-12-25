//! Writes one block of a direct file again and again, on compio, while it holds
//! a lock: `scripts/check-late-write.sh` kills it in the middle of a write.
//!
//! ```text
//! direct_writer DIR
//! ```
//!
//! It takes `DIR/LOCK`, then writes `DIR/block`. Whoever takes the lock after it
//! may rely on this: no write of this process lands from then on.

use std::fs::File;
use std::io;

use moonpool_core::local_prelude::*;
use moonpool_core::{AlignedBuf, CompioStorageProvider, DirectIo, OpenOptions};

/// A block of any device of the check.
const BLOCK: usize = 4096;

fn main() -> io::Result<()> {
    let dir = std::env::args().nth(1).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "give the directory to write")
    })?;
    let lock = File::create(format!("{dir}/LOCK"))?;
    lock.lock()?;
    let runtime = compio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let options = OpenOptions::create_write()
            .read(true)
            .direct_io(DirectIo::Optional);
        let storage = CompioStorageProvider::new();
        let file = storage.open(&format!("{dir}/block"), options).await?;
        if !file.is_direct_io() {
            return Err(io::Error::other("the file system has no direct I/O"));
        }
        file.allocate(BLOCK as u64).await?;
        file.sync_all().await?;
        println!("writing on {:?}", runtime.driver_type());
        let mut block = AlignedBuf::zeroed(BLOCK, file.constraints().memory_alignment());
        loop {
            block = file.write_at_aligned(0, block).await?.1;
        }
    })
}
