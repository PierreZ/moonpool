//! What a journal is keyed by: [`Key`].
//!
//! On disk a key is bytes, compared as bytes (lexicographic, a prefix
//! first), as in bitcask. A `u64` position is its 8 bytes big-endian, so
//! byte order is numeric order and a range of positions means the same
//! range of keys; in memory it stays a `u64`, so a journal of positions
//! pays nothing for keys it does not use. A `Vec<u8>` key is its own bytes.

use std::fmt::Debug;

/// The longest key a journal takes, in bytes: one [`BLOCK`](crate::BLOCK).
/// [`JournalConfig::max_key_len`](crate::JournalConfig::max_key_len) can
/// lower it.
pub const MAX_KEY: usize = 4096;

mod sealed {
    pub trait Sealed {}
    impl Sealed for u64 {}
    impl Sealed for Vec<u8> {}
}

/// A journal key: `u64` (a position) or `Vec<u8>` (any bytes up to
/// [`MAX_KEY`]).
///
/// Sealed: the journal keeps its keydir in the key's [`Ord`], and reads
/// ranges and the floor from disk in byte order, so the two orders must be
/// the same. They are for these two types.
pub trait Key: sealed::Sealed + Clone + Ord + Debug + Send + Sync + 'static {
    /// The smallest key: the floor of a new journal.
    fn min_key() -> Self;

    /// The key's bytes on disk, appended to `out`.
    fn put_bytes(&self, out: &mut Vec<u8>);

    /// The number of bytes [`put_bytes`](Self::put_bytes) appends.
    fn byte_len(&self) -> usize;

    /// The key whose bytes are `bytes`, if this type has one.
    fn from_bytes(bytes: &[u8]) -> Option<Self>;

    /// The identifier of the key's record in a simulation
    /// (`moonpool_buggify::record!`): the position itself, or a 64-bit
    /// FNV-1a hash of the bytes. Two keys with one hash count as one record
    /// there: damage to one is charged to both, and a check that matches
    /// damage by record id would also excuse the other. With 64 bits and a
    /// simulation's few thousand keys, that is negligible.
    fn record_id(&self) -> u64;

    /// The key that comes `count` keys after this one, with no key between
    /// that is not counted. `None` past the last key, and for a type whose
    /// keys do not follow each other: between two byte keys there is always
    /// room for one more.
    fn after(&self, count: u64) -> Option<Self>;

    /// How many keys after `first` this one comes: the inverse of
    /// [`after`](Self::after). `None` when it comes before `first`.
    fn since(&self, first: &Self) -> Option<u64>;

    /// The key just before this one, when [`after`](Self::after) has one that
    /// leads here.
    fn before(&self) -> Option<Self>;

    /// Whether the keys of this type follow each other, so that a run of
    /// them needs no list.
    #[must_use]
    fn follows() -> bool {
        Self::min_key().after(1).is_some()
    }

    /// The key's bytes on disk.
    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.byte_len());
        self.put_bytes(&mut out);
        out
    }
}

impl Key for u64 {
    fn min_key() -> Self {
        0
    }

    fn put_bytes(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_be_bytes());
    }

    fn byte_len(&self) -> usize {
        8
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Some(u64::from_be_bytes(bytes.try_into().ok()?))
    }

    fn record_id(&self) -> u64 {
        *self
    }

    fn after(&self, count: u64) -> Option<Self> {
        self.checked_add(count)
    }

    fn since(&self, first: &Self) -> Option<u64> {
        self.checked_sub(*first)
    }

    fn before(&self) -> Option<Self> {
        self.checked_sub(1)
    }
}

impl Key for Vec<u8> {
    fn min_key() -> Self {
        Vec::new()
    }

    fn put_bytes(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self);
    }

    fn byte_len(&self) -> usize {
        self.len()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Some(bytes.to_vec())
    }

    fn record_id(&self) -> u64 {
        // FNV-1a, 64 bits: the same on every replica and every build.
        self.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }

    fn after(&self, _: u64) -> Option<Self> {
        None
    }

    fn since(&self, _: &Self) -> Option<u64> {
        None
    }

    fn before(&self) -> Option<Self> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::Key;

    /// A small deterministic generator: no dependency for one test.
    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn big_endian_order_is_numeric_order() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let edges = [0, 1, 255, 256, u64::from(u32::MAX), u64::MAX - 1, u64::MAX];
        let mut values: Vec<u64> = edges.to_vec();
        for _ in 0..2000 {
            let value = next(&mut state);
            // Mixed magnitudes: small, mid and large numbers.
            values.push(value >> (value % 64));
        }
        for a in &values {
            for b in values.iter().take(64) {
                assert_eq!(a.cmp(b), a.to_bytes().cmp(&b.to_bytes()), "{a} vs {b}");
            }
            assert_eq!(u64::from_bytes(&a.to_bytes()), Some(*a));
        }
    }

    #[test]
    fn a_u64_key_is_eight_bytes_and_a_byte_key_any() {
        assert_eq!(u64::from_bytes(&[1; 7]), None);
        assert_eq!(u64::from_bytes(&[1; 9]), None);
        assert_eq!(Vec::<u8>::from_bytes(&[]), Some(Vec::new()));
        assert!(Vec::<u8>::min_key() < vec![0]);
        assert_eq!(42_u64.record_id(), 42);
        assert_ne!(b"a".to_vec().record_id(), b"b".to_vec().record_id());
    }
}
