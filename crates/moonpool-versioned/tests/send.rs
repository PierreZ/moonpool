//! The store is written against the local provider traits, so nothing in
//! its signatures promises `Send`. Over a `Send` provider it must still be
//! `Send`, and so must every future its async methods return, or a Tokio
//! service could not hold it across an `.await` in a spawned task. These
//! assertions are checked when this file compiles; the test only runs them.

use moonpool_core::TokioStorageProvider;
use moonpool_versioned::{Batch, Config, StoreId, VersionedStore};

type Plain = VersionedStore<TokioStorageProvider>;

fn is_send<T: Send>(_: &T) {}

const fn send<T: Send>() {}

/// Build each future of `store`'s async methods, and drop it unpolled.
fn method_futures_are_send(store: &mut Plain, batch: &Batch)
where
    Plain: Send + Sync,
{
    is_send(&store.get(b"k", 1));
    is_send(&store.scan(.., 1, 10));
    is_send(&store.check_invariants());
    is_send(&store.commit());
    is_send(&store.apply(2, batch));
}

#[test]
fn a_store_over_tokio_is_send() {
    send::<Plain>();
}

#[test]
fn the_futures_of_a_store_over_tokio_are_send() {
    let provider = TokioStorageProvider::new();
    is_send(&Plain::create(
        provider.clone(),
        "dir",
        StoreId(1),
        Config::default(),
    ));
    is_send(&Plain::create_at(
        provider.clone(),
        "dir",
        StoreId(1),
        Config::default(),
        1,
        Vec::new(),
    ));
    is_send(&Plain::open(provider, "dir", StoreId(1), Config::default()));
    let plain: fn(&mut Plain, &Batch) = method_futures_are_send;
    let _ = plain;
}
