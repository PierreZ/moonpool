//! Per-value bucketed accounting for `assert_sometimes_each!`.
//!
//! Each unique combination of identity key values creates one bucket. On first
//! discovery, on every quality-watermark improvement, and when a clearly
//! shorter timeline reaches the best quality, the accounting calls
//! `on_discovery` (in the `hooks` module). With no hook installed the call is a
//! no-op (pure accounting); the exploration backend records it into a per-run
//! discovery journal.
//!
//! # Memory Layout
//!
//! ```text
//! [next_bucket: u32, dropped_allocations: u32, buckets: [EachBucket; MAX_EACH_BUCKETS]]
//! ```
//!
//! The `next_bucket` counter is incremented atomically (via `AtomicU32::fetch_add`)
//! to allocate new buckets safely across process boundaries. An observation
//! that finds the table full, or a bucket whose initializer never published
//! it, is counted in `dropped_allocations`, and one whose identity collides
//! with a different key set flags the bucket `conflicted`; moonpool-sim
//! reports both as always-violations, so neither loss is silent.

use std::sync::atomic::Ordering;

use crate::hooks::{DiscoveryKind, on_discovery, timeline_length};
use crate::slots::{fnv1a_64, msg_hash};
use crate::table::{self, Claim, Entry, atomic};

/// Maximum number of `EachBucket` slots.
pub const MAX_EACH_BUCKETS: usize = 256;

/// Maximum number of identity keys per bucket.
pub const MAX_EACH_KEYS: usize = 6;

/// Maximum length of the assertion message stored in a bucket.
const EACH_MSG_LEN: usize = 32;

/// A timeline is a better way to a bucket of the same quality when it is
/// shorter by more than one part in `MIN_GAIN`. Each better way makes the
/// explorer start again from it, so a gain of a few draws is not worth one.
const MIN_GAIN: u64 = 8;

/// Total memory size for the `EachBucket` region.
pub const EACH_BUCKET_MEM_SIZE: usize = 8 + MAX_EACH_BUCKETS * std::mem::size_of::<EachBucket>();

/// One bucket's state for per-value bucketed assertions.
///
/// Each unique combination of identity key values creates one bucket.
/// Re-signals when `best_score` improves, or when a clearly shorter timeline
/// reaches the same score.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EachBucket {
    /// 64-bit FNV-1a hash of the assertion message string.
    pub site_hash: u64,
    /// Hash of (`site_hash` + identity key values) — uniquely identifies this bucket.
    pub bucket_hash: u64,
    /// CAS guard: 0 = not yet discovered, 1 = first discovery signalled.
    pub discovered: u8,
    /// Number of identity keys stored in `key_values`.
    pub num_keys: u8,
    /// Number of quality keys (0-4). 0 means no quality tracking.
    pub has_quality: u8,
    /// Publication state: zero = unused, one = initializing, two = ready.
    published: u8,
    /// Number of times this bucket has been hit (atomic increment).
    pub pass_count: u32,
    /// Best packed quality watermark (see [`unpack_quality`]), compared as an
    /// unsigned integer so the packing's lexicographic order is preserved.
    pub best_score: u64,
    /// Length of the shortest timeline that reached the bucket with
    /// `best_score`, in draws from the root (see
    /// [`DiscoveryHooks::timeline_length`](crate::DiscoveryHooks::timeline_length)).
    pub shortest: u64,
    /// Identity key values for display/debugging.
    pub key_values: [i64; MAX_EACH_KEYS],
    /// Assertion message string (null-terminated C-style).
    pub msg: [u8; EACH_MSG_LEN],
    /// Set (to 1) when an observation reached this bucket with a different
    /// message or different identity key values that hashed to the same
    /// identity. Such an observation is not accounted here; the flag makes
    /// the collision a reported violation instead of a silent merge.
    pub conflicted: u8,
}

impl EachBucket {
    /// Get the assertion message as a string slice.
    #[must_use]
    pub fn msg_str(&self) -> &str {
        table::msg_str(&self.msg)
    }
}

impl Entry for EachBucket {
    /// (`site_hash`, `bucket_hash`).
    type Id = (u64, u64);
    const CAPACITY: usize = MAX_EACH_BUCKETS;

    fn home((site_hash, bucket_hash): (u64, u64)) -> u64 {
        site_hash ^ bucket_hash.rotate_left(32)
    }

    unsafe fn published(entry: *mut Self) -> *const u8 {
        unsafe { &raw const (*entry).published }
    }

    unsafe fn load_id(entry: *mut Self) -> (u64, u64) {
        unsafe {
            (
                atomic(&raw const (*entry).site_hash).load(Ordering::Relaxed),
                atomic(&raw const (*entry).bucket_hash).load(Ordering::Relaxed),
            )
        }
    }

    unsafe fn store_id(entry: *mut Self, (site_hash, bucket_hash): (u64, u64)) {
        unsafe {
            atomic(&raw const (*entry).site_hash).store(site_hash, Ordering::Relaxed);
            atomic(&raw const (*entry).bucket_hash).store(bucket_hash, Ordering::Relaxed);
        }
    }
}

/// Bucket identity: `site_hash` mixed with each identity key's name and value
/// via FNV-1a. The name is followed by a `0xff` separator (never a UTF-8
/// byte), so `("ab", v)` and `("a", ..), ("b", ..)` cannot run together.
/// Quality values are NOT included — they're watermarks, not identity keys.
fn bucket_hash(site_hash: u64, keys: &[(&str, i64)]) -> u64 {
    keys.iter().fold(site_hash, |h, &(name, val)| {
        let h = fnv1a_64(h, name.bytes().chain([0xff]));
        fnv1a_64(h, val.to_le_bytes())
    })
}

/// The identity key values as a bucket stores them.
fn stored_key_values(keys: &[(&str, i64)]) -> [i64; MAX_EACH_KEYS] {
    let mut key_values = [0i64; MAX_EACH_KEYS];
    for (slot, &(_, v)) in key_values.iter_mut().zip(keys) {
        *slot = v;
    }
    key_values
}

/// Whether a published bucket was allocated for exactly this observation's
/// identity: the same (truncated) message and the same identity key values.
///
/// # Safety
///
/// `bucket` must point to a published bucket; its metadata is immutable once
/// published.
unsafe fn same_bucket(bucket: *const EachBucket, keys: &[(&str, i64)], msg: &str) -> bool {
    unsafe {
        usize::from((*bucket).num_keys) == keys.len().min(MAX_EACH_KEYS)
            && (*bucket).key_values == stored_key_values(keys)
            && (*bucket).msg == table::msg_buf::<EACH_MSG_LEN>(msg)
    }
}

/// Find an existing bucket or allocate a new one by (`site_hash`, `bucket_hash`).
///
/// Returns `None` if `EachBucket` memory is not initialized, if the
/// observation cannot be tracked (the table is full, or another claimant never
/// finished initializing the bucket — both counted as dropped), or if the
/// bucket belongs to a different identity that hashed alike (flagged as
/// conflicted on the bucket).
fn find_or_alloc_each_bucket(
    site_hash: u64,
    bucket_hash: u64,
    keys: &[(&str, i64)],
    msg: &str,
    has_quality: u8,
) -> Option<*mut EachBucket> {
    let ptr = crate::region::each_bucket_ptr();
    if ptr.is_null() {
        return None;
    }
    let init = |bucket: *mut EachBucket| {
        let key_values = stored_key_values(keys);
        let num_keys = keys.len().min(MAX_EACH_KEYS);
        // Safety: `claim` hands out an unpublished bucket this call owns.
        unsafe {
            (*bucket).discovered = 0;
            (*bucket).num_keys =
                u8::try_from(num_keys).expect("num_keys capped at MAX_EACH_KEYS=6");
            (*bucket).has_quality = has_quality;
            (*bucket).pass_count = 0;
            (*bucket).best_score = 0;
            (*bucket).shortest = u64::MAX;
            (*bucket).key_values = key_values;
            (*bucket).msg = table::msg_buf(msg);
            (*bucket).conflicted = 0;
        }
    };
    // Safety: ptr was allocated with EACH_BUCKET_MEM_SIZE bytes.
    match unsafe { table::claim(ptr, (site_hash, bucket_hash), init) } {
        // Safety: `claim` returns published buckets only.
        Claim::Entry(bucket) if unsafe { same_bucket(bucket, keys, msg) } => Some(bucket),
        Claim::Entry(bucket) => {
            // Safety: the bucket is published and the flag is only ever set.
            unsafe { atomic(&raw const (*bucket).conflicted).store(1, Ordering::Relaxed) };
            None
        }
        Claim::Busy | Claim::Full => {
            // Safety: ptr was allocated with EACH_BUCKET_MEM_SIZE bytes.
            unsafe { table::count_dropped(ptr) };
            None
        }
    }
}

/// Largest quality value a key can hold. A larger value saturates to it.
pub const MAX_QUALITY: i64 = 0xffff;

/// Pack up to 4 quality key values into a single u64 for lexicographic comparison.
///
/// First key gets the highest 16 bits (highest priority). Each value is
/// clamped to `0..=`[`MAX_QUALITY`] before the pack: a negative value counts
/// as 0 and a larger value saturates. A wrap to the low 16 bits would make a
/// value above the limit look small and a negative value look large, so the
/// best quality of a bucket would go wrong. Callers that need more fidelity
/// must scale values into the range.
/// The result is unsigned: a first key at or above `0x8000` must still compare
/// greater than one below it, which a signed packing would reverse.
fn pack_quality(quality: &[(&str, i64)]) -> u64 {
    quality
        .iter()
        .take(4)
        .enumerate()
        .fold(0u64, |packed, (i, &(_, v))| {
            let shift = (3 - i) * 16;
            // The clamp keeps the value in 0..=0xffff, so the cast is exact.
            packed | (v.clamp(0, MAX_QUALITY).cast_unsigned() << shift)
        })
}

/// Unpack a packed quality score back into individual values for display.
#[must_use]
pub fn unpack_quality(packed: u64, n: u8) -> Vec<i64> {
    (0..usize::from(n.min(4)))
        .map(|i| {
            let shift = (3 - i) * 16;
            // Extract the low 16 bits at the shifted position (mirrors pack_quality).
            i64::try_from((packed >> shift) & 0xffff).unwrap_or_default()
        })
        .collect()
}

/// Backing function for per-value bucketed assertions.
///
/// Each unique combination of identity key values creates one bucket.
/// Signals discovery on first hit. Optional quality keys re-signal when the
/// packed quality score improves (CAS loop on `best_score`).
///
/// This is a no-op if `EachBucket` memory is not initialized.
pub fn assertion_sometimes_each(msg: &str, keys: &[(&str, i64)], quality: &[(&str, i64)]) {
    let site_hash = msg_hash(msg);
    let bucket_hash = bucket_hash(site_hash, keys);

    // `min(4)` guarantees the value fits in u8, so the cast is lossless.
    let has_quality = u8::try_from(quality.len().min(4)).unwrap_or(4);

    let Some(bucket) = find_or_alloc_each_bucket(site_hash, bucket_hash, keys, msg, has_quality)
    else {
        return;
    };

    crate::reach::reached(site_hash, msg);

    // Safety: bucket points to valid memory. Atomic operations are used for
    // cross-process safety when concurrent worker processes share the region.
    unsafe {
        // Increment pass count.
        atomic(&raw const (*bucket).pass_count).fetch_add(1, Ordering::Relaxed);

        // Advance the quality watermark before publishing discovery. Using a
        // monotonic RMW here prevents a first-discovery worker from overwriting
        // a better score recorded concurrently by another worker.
        let score = pack_quality(quality);
        let best = atomic(&raw const (*bucket).best_score).fetch_max(score, Ordering::Relaxed);
        let length = timeline_length();
        let shortest = atomic(&raw const (*bucket).shortest);
        let better_way = if score > best {
            shortest.store(length, Ordering::Relaxed);
            true
        } else {
            score == best && {
                let old = shortest.load(Ordering::Relaxed);
                length < old - old / MIN_GAIN
                    && shortest.fetch_min(length, Ordering::Relaxed) > length
            }
        };

        // Signal discovery on first hit: CAS discovered from 0 → 1.
        let first_discovery = atomic(&raw const (*bucket).discovered)
            .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();

        if first_discovery {
            on_discovery(DiscoveryKind::BucketFirst, bucket_hash);
        } else if better_way {
            on_discovery(DiscoveryKind::BucketQuality, bucket_hash);
        }
    }
}

/// Read the number of `sometimes_each` observations that could not be
/// tracked: the table was full, or the bucket's initializer never published
/// it.
///
/// The counter lives in the bucket region header, so exploration timelines
/// backed by `MAP_SHARED` memory contribute to one cumulative value. Returns
/// zero if `EachBucket` memory is not initialized.
#[must_use]
pub fn each_bucket_dropped_allocations() -> u32 {
    let ptr = crate::region::each_bucket_ptr();
    if ptr.is_null() {
        return 0;
    }
    // Safety: ptr points to EACH_BUCKET_MEM_SIZE bytes.
    unsafe { table::dropped_allocations(ptr) }
}

/// Read all recorded `EachBucket` entries.
///
/// Returns an empty vector if `EachBucket` memory is not initialized.
#[must_use]
pub fn each_bucket_read_all() -> Vec<EachBucket> {
    let ptr = crate::region::each_bucket_ptr();
    if ptr.is_null() {
        return Vec::new();
    }
    // Safety: ptr was allocated with EACH_BUCKET_MEM_SIZE bytes. Mutable
    // accounting fields are loaded atomically while immutable metadata is read
    // only after acquiring the publication latch.
    unsafe {
        table::published_entries::<EachBucket>(ptr)
            .map(|bucket| EachBucket {
                site_hash: (*bucket).site_hash,
                bucket_hash: (*bucket).bucket_hash,
                discovered: atomic(&raw const (*bucket).discovered).load(Ordering::Relaxed),
                num_keys: (*bucket).num_keys,
                has_quality: (*bucket).has_quality,
                published: table::READY,
                pass_count: atomic(&raw const (*bucket).pass_count).load(Ordering::Relaxed),
                best_score: atomic(&raw const (*bucket).best_score).load(Ordering::Relaxed),
                shortest: atomic(&raw const (*bucket).shortest).load(Ordering::Relaxed),
                key_values: (*bucket).key_values,
                msg: (*bucket).msg,
                conflicted: atomic(&raw const (*bucket).conflicted).load(Ordering::Relaxed),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_hash_is_a_stable_wire_format() {
        assert_eq!(
            bucket_hash(msg_hash("site"), &[("a", 1), ("b", -2)]),
            0xdc3e_fb78_d2b2_0639
        );
    }

    #[test]
    fn test_pack_unpack_quality_roundtrip() {
        let quality = &[("health", 100i64), ("armor", 50i64), ("mana", 200i64)];
        let packed = pack_quality(quality);
        let unpacked = unpack_quality(packed, 3);
        assert_eq!(unpacked, vec![100, 50, 200]);
    }

    #[test]
    fn test_pack_quality_single() {
        let quality = &[("health", 42i64)];
        let packed = pack_quality(quality);
        let unpacked = unpack_quality(packed, 1);
        assert_eq!(unpacked, vec![42]);
    }

    #[test]
    fn test_each_bucket_size_stable() {
        // EachBucket must have a stable size for shared memory layout.
        // site_hash(8) + bucket_hash(8) + 1+1+1+1 + pass_count(4) +
        // best_score(8) + shortest(8) + key_values(6*8) + msg(32) +
        // conflicted(1) + pad(7) = 128 bytes
        assert_eq!(std::mem::size_of::<EachBucket>(), 128);
    }

    #[test]
    fn a_shorter_timeline_with_the_same_quality_is_a_discovery() {
        use std::cell::Cell;
        thread_local! {
            static LENGTH: Cell<u64> = const { Cell::new(0) };
            static SIGNALS: Cell<u32> = const { Cell::new(0) };
        }
        crate::region::init();
        crate::region::reset();
        crate::hooks::set_discovery_hooks(crate::hooks::DiscoveryHooks {
            on_discovery: |_, _| SIGNALS.set(SIGNALS.get() + 1),
            timeline_length: || LENGTH.get(),
        });
        let signals = |length, health| {
            LENGTH.set(length);
            SIGNALS.set(0);
            assertion_sometimes_each("floor", &[("level", 4)], &[("health", health)]);
            SIGNALS.get()
        };

        assert_eq!(signals(800, 50), 1, "the first way");
        assert_eq!(signals(900, 50), 0, "a longer way");
        assert_eq!(signals(700, 50), 0, "a gain of one eighth is too small");
        assert_eq!(signals(699, 50), 1, "a clearly shorter way");
        assert_eq!(signals(699, 50), 0, "the same way again");
        assert_eq!(signals(100, 40), 0, "shorter, but in worse health");
        assert_eq!(signals(2000, 60), 1, "longer, but in better health");
        assert_eq!(signals(1000, 60), 1, "shorter than the healthiest way");

        crate::hooks::clear_discovery_hooks();
        crate::region::clear();
    }

    #[test]
    fn snapshots_skip_buckets_until_metadata_is_published() {
        crate::region::init();
        crate::region::reset();
        let buckets = crate::region::each_bucket_ptr();

        // Simulate an allocator that reserved index zero but has not finished
        // initializing its metadata. Readers must not expose the zeroed bucket.
        // Safety: `init` installed a correctly aligned bucket region.
        unsafe {
            table::header_word(buckets, 0).store(1, Ordering::Release);
        }
        assert!(each_bucket_read_all().is_empty());
        crate::region::clear();
    }

    #[test]
    fn test_each_bucket_read_all_when_inactive() {
        // Should return empty when not initialized.
        let buckets = each_bucket_read_all();
        assert!(buckets.is_empty());
    }

    #[test]
    fn test_assertion_sometimes_each_noop_when_inactive() {
        // Should not panic when EachBucket memory is not initialized.
        assertion_sometimes_each("test", &[("key", 1)], &[]);
    }

    #[test]
    fn test_quality_watermark_only_moves_forward() {
        crate::region::init();

        assertion_sometimes_each("quality", &[("key", 1)], &[("score", 10)]);
        assertion_sometimes_each("quality", &[("key", 1)], &[("score", 5)]);
        assertion_sometimes_each("quality", &[("key", 1)], &[("score", 20)]);

        let buckets = each_bucket_read_all();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].pass_count, 3);
        assert_eq!(unpack_quality(buckets[0].best_score, 1), vec![20]);

        crate::region::clear();
    }

    #[test]
    fn packed_quality_orders_across_the_sign_boundary() {
        let score = |v: i64| pack_quality(&[("q", v)]);
        assert!(score(0x8000) > score(0x7fff));
        assert!(score(60000) > score(50000));
        assert!(score(50000) > score(10));
        assert!(score(0xffff) > score(0x8000));
        // Lower-priority keys still break ties under a high first key.
        assert!(
            pack_quality(&[("a", 0xffff), ("b", 2)]) > pack_quality(&[("a", 0xffff), ("b", 1)])
        );
        assert_eq!(unpack_quality(score(0xffff), 1), vec![0xffff]);
    }

    /// Quality values out of `0..=MAX_QUALITY` saturate. They do not wrap
    /// (#462 (quality wraps at 16 bits)).
    #[test]
    fn packed_quality_saturates_out_of_range_values() {
        let score = |v: i64| unpack_quality(pack_quality(&[("q", v)]), 1);
        assert_eq!(score(0), vec![0]);
        assert_eq!(score(MAX_QUALITY), vec![MAX_QUALITY]);
        assert_eq!(score(MAX_QUALITY + 1), vec![MAX_QUALITY]);
        assert_eq!(score(70_000), vec![MAX_QUALITY]);
        assert_eq!(score(i64::MAX), vec![MAX_QUALITY]);
        assert_eq!(score(-1), vec![0]);
        assert_eq!(score(i64::MIN), vec![0]);
        // A saturated first key does not spill into the second key.
        assert_eq!(
            unpack_quality(pack_quality(&[("a", 70_000), ("b", 3)]), 2),
            vec![MAX_QUALITY, 3]
        );
    }

    /// Progress above the limit keeps the saturated best, and a negative
    /// value never replaces a real best (#462).
    #[test]
    fn quality_watermark_saturates_and_ignores_negative_values() {
        crate::region::init();
        crate::region::reset();

        let key = &[("key", 1)];
        for value in [65_535, 65_536, 70_000] {
            assertion_sometimes_each("large", key, &[("score", value)]);
        }
        for value in [5, -1] {
            assertion_sometimes_each("negative", key, &[("score", value)]);
        }

        let best = |msg: &str| {
            let buckets = each_bucket_read_all();
            let bucket = buckets
                .iter()
                .find(|b| b.msg_str() == msg)
                .expect("bucket exists");
            unpack_quality(bucket.best_score, 1)
        };
        assert_eq!(best("large"), vec![MAX_QUALITY]);
        assert_eq!(best("negative"), vec![5]);

        crate::region::clear();
    }

    #[test]
    fn quality_watermark_crosses_the_sign_boundary() {
        crate::region::init();
        crate::region::reset();

        let key = &[("key", 1)];
        assertion_sometimes_each("sign", key, &[("score", 50000)]);
        assertion_sometimes_each("sign", key, &[("score", 10)]);
        assertion_sometimes_each("sign", key, &[("score", 60000)]);
        assertion_sometimes_each("sign", key, &[("score", 0x7fff)]);

        let buckets = each_bucket_read_all();
        assert_eq!(buckets.len(), 1);
        assert_eq!(unpack_quality(buckets[0].best_score, 1), vec![60000]);

        crate::region::clear();
    }

    #[test]
    fn quality_watermark_crosses_the_sign_boundary_concurrently() {
        crate::region::init();
        crate::region::reset();
        let buckets = crate::region::each_bucket_ptr() as usize;

        // Threads share the heap region by pointer; the region's thread-locals
        // are installed per thread without taking ownership.
        let handles: Vec<_> = [0x7fffi64, 0x8000, 10, 0xfffe, 0x8001, 1]
            .into_iter()
            .map(|v| {
                std::thread::spawn(move || {
                    let table = std::alloc::Layout::from_size_align(
                        crate::slots::ASSERTION_TABLE_MEM_SIZE,
                        8,
                    )
                    .expect("layout");
                    // Safety: a zeroed scratch table plus the shared bucket
                    // region, both outliving this thread's accounting.
                    unsafe {
                        let scratch = std::alloc::alloc_zeroed(table);
                        crate::region::install_region(scratch, buckets as *mut u8);
                        for _ in 0..100 {
                            assertion_sometimes_each("concurrent", &[("key", 1)], &[("q", v)]);
                        }
                        crate::region::clear();
                        std::alloc::dealloc(scratch, table);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("worker thread");
        }

        let buckets = each_bucket_read_all();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].pass_count, 600);
        assert_eq!(unpack_quality(buckets[0].best_score, 1), vec![0xfffe]);

        crate::region::clear();
    }

    /// Key names are part of a bucket's identity: the same values under
    /// different names are different buckets (#260).
    #[test]
    fn key_names_distinguish_buckets() {
        crate::region::init();
        crate::region::reset();

        assertion_sometimes_each("named", &[("floor", 1)], &[]);
        assertion_sometimes_each("named", &[("room", 1)], &[]);

        let buckets = each_bucket_read_all();
        assert_eq!(buckets.len(), 2);
        assert!(buckets.iter().all(|bucket| bucket.conflicted == 0));
        crate::region::clear();
    }

    /// An observation whose identity hashes onto a bucket holding different
    /// key values is flagged, not merged into it (#260).
    #[test]
    fn a_bucket_collision_is_flagged_instead_of_merged() {
        crate::region::init();
        crate::region::reset();

        assertion_sometimes_each("collide", &[("key", 1)], &[]);
        // Forge a collision: rewrite the stored identity so that the
        // observation of key = 2 hashes onto the bucket holding key = 1.
        let ptr = crate::region::each_bucket_ptr();
        let site = msg_hash("collide");
        // Move the key = 1 bucket to the home of key = 2 and give it the
        // identity of key = 2.
        // Safety: `init` installed a correctly aligned bucket region, and the
        // bucket at the home of key = 1 is published.
        unsafe {
            let base = ptr.add(8).cast::<()>().cast::<EachBucket>();
            let one = (site, bucket_hash(site, &[("key", 1)]));
            let two = (site, bucket_hash(site, &[("key", 2)]));
            let from = base.add(table::home_index::<EachBucket>(one));
            let to = base.add(table::home_index::<EachBucket>(two));
            assert_ne!(from, to, "the forged move needs two homes");
            std::ptr::copy_nonoverlapping(from, to, 1);
            atomic(<EachBucket as Entry>::published(from)).store(0, Ordering::Release);
            <EachBucket as Entry>::store_id(to, two);
        }
        assertion_sometimes_each("collide", &[("key", 2)], &[]);

        let buckets = each_bucket_read_all();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].key_values[0], 1);
        assert_eq!(
            buckets[0].pass_count, 1,
            "the colliding observation is not merged"
        );
        assert_eq!(buckets[0].conflicted, 1);
        crate::region::clear();
    }

    /// A bucket whose initializer died before publishing it costs later
    /// observations a bounded wait and a dropped count, never a hang (#261).
    #[test]
    fn an_orphaned_initializing_bucket_counts_as_dropped() {
        crate::region::init();
        crate::region::reset();
        let ptr = crate::region::each_bucket_ptr();
        let site = msg_hash("orphan");

        // Safety: `init` installed a correctly aligned bucket region.
        unsafe {
            let id = (site, bucket_hash(site, &[("key", 1)]));
            let bucket = ptr
                .add(8)
                .cast::<()>()
                .cast::<EachBucket>()
                .add(table::home_index::<EachBucket>(id));
            table::header_word(ptr, 0).store(1, Ordering::Release);
            <EachBucket as Entry>::store_id(bucket, id);
            atomic(<EachBucket as Entry>::published(bucket)).store(1, Ordering::Release);
        }

        assertion_sometimes_each("orphan", &[("key", 1)], &[]);
        assert_eq!(each_bucket_dropped_allocations(), 1);
        assert!(each_bucket_read_all().is_empty());
        crate::region::clear();
    }

    #[test]
    fn counts_bucket_allocations_dropped_after_the_table_is_full() {
        crate::region::init();
        crate::region::reset();

        for index in 0..MAX_EACH_BUCKETS {
            let key = i64::try_from(index).expect("small index");
            assertion_sometimes_each("capacity", &[("key", key)], &[]);
        }
        assert_eq!(each_bucket_read_all().len(), MAX_EACH_BUCKETS);
        assert_eq!(each_bucket_dropped_allocations(), 0);

        assertion_sometimes_each("capacity", &[("key", -1)], &[]);
        assertion_sometimes_each("capacity", &[("key", -2)], &[]);
        // An existing bucket still records.
        assertion_sometimes_each("capacity", &[("key", 0)], &[]);

        assert_eq!(each_bucket_dropped_allocations(), 2);
        crate::region::reset();
        assert_eq!(each_bucket_dropped_allocations(), 0);
        crate::region::clear();
    }
}
