//! The bytes of one image of a file, in pages that two images can share.
//!
//! A file has two images (see [`image`](super::image)), and most of the time
//! they hold the same bytes. A page that both hold the same is in memory one
//! time. The first write to it gives the writer its own copy.

use std::{
    ops::{Index, IndexMut, Range},
    sync::{Arc, LazyLock},
};

/// The bytes of one page. A sector is always whole inside one page.
pub(super) const PAGE: usize = 4096;

const _: () = assert!(PAGE.is_multiple_of(super::faults::SECTOR_SIZE));

type Page = Arc<[u8; PAGE]>;

/// The page that nothing wrote: every hole of every file.
static ZEROS: LazyLock<Page> = LazyLock::new(|| Arc::new([0; PAGE]));

/// A growable byte array in shared pages.
///
/// The bytes of the last page past the length are always zeros, so two pages
/// that are equal can be shared, also when the lengths differ.
///
/// An index with a range gives a slice, so the range must lie in one page: a
/// range of one sector always does.
#[derive(Debug, Clone, Default)]
pub(super) struct Pages {
    pages: Vec<Page>,
    len: usize,
}

impl Pages {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// The bytes of `range`, inside one page, or `None` past the end.
    pub(super) fn get(&self, range: Range<usize>) -> Option<&[u8]> {
        (range.start <= range.end && range.end <= self.len).then(|| &self[range])
    }

    /// Set the length. The bytes gained are zeros.
    pub(super) fn resize(&mut self, len: usize) {
        self.pages
            .resize_with(len.div_ceil(PAGE), || Arc::clone(&ZEROS));
        let end = len % PAGE;
        if len < self.len
            && end > 0
            && let Some(last) = self.pages.last_mut()
            && last[end..].iter().any(|byte| *byte != 0)
        {
            Arc::make_mut(last)[end..].fill(0);
        }
        self.len = len;
    }

    /// Cut the bytes past `len`. A shorter array stays as it is.
    pub(super) fn truncate(&mut self, len: usize) {
        self.resize(len.min(self.len));
    }

    /// Copy the bytes from `start` on into `out`.
    pub(super) fn read(&self, start: usize, out: &mut [u8]) {
        let mut done = 0;
        for part in by_page(start..start + out.len()) {
            let to = done + part.len();
            out[done..to].copy_from_slice(&self[part]);
            done = to;
        }
    }

    /// Put `data` at `start`, inside the length.
    pub(super) fn write(&mut self, start: usize, data: &[u8]) {
        assert!(start + data.len() <= self.len, "a write past the end");
        let mut rest = data;
        for part in by_page(start..start + data.len()) {
            let bytes;
            (bytes, rest) = rest.split_at(part.len());
            let page = &mut self.pages[part.start / PAGE];
            match <&[u8; PAGE]>::try_from(bytes) {
                // Nothing of the old page stays: do not copy it first.
                Ok(whole) if Arc::get_mut(page).is_none() => *page = Arc::new(*whole),
                _ => {
                    let at = part.start % PAGE;
                    Arc::make_mut(page)[at..at + bytes.len()].copy_from_slice(bytes);
                }
            }
        }
    }

    /// Take the bytes of `range`, inside one page, from `other`. When that
    /// makes the two pages equal, the two images share one from here on.
    pub(super) fn take(&mut self, other: &Self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let (index, within) = self.locate(&range);
        assert!(range.end <= other.len, "a copy from past the end");
        let (to, from) = (&mut self.pages[index], &other.pages[index]);
        if Arc::ptr_eq(to, from) {
            return;
        }
        if to[..within.start] == from[..within.start] && to[within.end..] == from[within.end..] {
            *to = Arc::clone(from);
        } else {
            Arc::make_mut(to)[within.clone()].copy_from_slice(&from[within]);
        }
    }

    /// All the bytes, in one piece.
    pub(super) fn to_vec(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.len];
        self.read(0, &mut bytes);
        bytes
    }

    /// The page of `range` and the range inside it.
    fn locate(&self, range: &Range<usize>) -> (usize, Range<usize>) {
        assert!(range.end <= self.len, "a range past the end");
        let index = range.start / PAGE;
        let start = range.start % PAGE;
        let end = start + range.len();
        assert!(end <= PAGE, "a range over two pages");
        (index, start..end)
    }
}

/// `range`, cut where a page ends.
fn by_page(range: Range<usize>) -> impl Iterator<Item = Range<usize>> {
    let mut start = range.start;
    std::iter::from_fn(move || {
        let end = range.end.min((start / PAGE + 1) * PAGE);
        let part = start..end;
        start = end;
        (!part.is_empty()).then_some(part)
    })
}

impl Index<usize> for Pages {
    type Output = u8;

    fn index(&self, at: usize) -> &u8 {
        &self[at..at + 1][0]
    }
}

impl IndexMut<usize> for Pages {
    fn index_mut(&mut self, at: usize) -> &mut u8 {
        &mut self[at..at + 1][0]
    }
}

impl Index<Range<usize>> for Pages {
    type Output = [u8];

    fn index(&self, range: Range<usize>) -> &[u8] {
        if range.is_empty() {
            return &[];
        }
        let (index, within) = self.locate(&range);
        &self.pages[index][within]
    }
}

impl IndexMut<Range<usize>> for Pages {
    fn index_mut(&mut self, range: Range<usize>) -> &mut [u8] {
        if range.is_empty() {
            return &mut [];
        }
        let (index, within) = self.locate(&range);
        &mut Arc::make_mut(&mut self.pages[index])[within]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    use super::super::faults::SECTOR_SIZE;
    use super::{PAGE, Pages, ZEROS, by_page};

    /// The pages that both images hold in one piece of memory.
    fn shared(one: &Pages, two: &Pages) -> usize {
        let pairs = one.pages.iter().zip(&two.pages);
        pairs.filter(|(one, two)| Arc::ptr_eq(one, two)).count()
    }

    #[test]
    fn a_range_is_cut_where_a_page_ends() {
        let parts: Vec<_> = by_page(PAGE - 1..2 * PAGE + 1).collect();
        assert_eq!(
            parts,
            [PAGE - 1..PAGE, PAGE..2 * PAGE, 2 * PAGE..2 * PAGE + 1]
        );
        assert_eq!(by_page(PAGE..PAGE).count(), 0);
    }

    #[test]
    fn a_hole_costs_no_page() {
        let mut pages = Pages::default();
        pages.resize(3 * PAGE + 1);
        assert!(pages.pages.iter().all(|page| Arc::ptr_eq(page, &ZEROS)));
        pages.write(PAGE, &[1]);
        assert_eq!(pages[PAGE], 1);
        assert_eq!(ZEROS[0], 0, "the write went to a copy");
    }

    #[test]
    fn a_page_is_shared_when_its_last_different_sector_is_taken() {
        let mut new = Pages::default();
        new.resize(2 * PAGE);
        new.write(0, &[1; 2 * PAGE]);
        let mut old = Pages::default();
        old.resize(2 * PAGE);
        for sector in 0..PAGE / SECTOR_SIZE {
            assert_eq!(shared(&old, &new), 0);
            old.take(&new, sector * SECTOR_SIZE..(sector + 1) * SECTOR_SIZE);
        }
        assert_eq!(shared(&old, &new), 1);
        new.write(3, &[2]);
        assert_eq!((old[3], new[3]), (1, 2), "a write ends the sharing");
        assert_eq!(shared(&old, &new), 0);
    }

    #[test]
    #[should_panic(expected = "a range over two pages")]
    fn a_slice_over_two_pages_is_refused() {
        let mut pages = Pages::default();
        pages.resize(2 * PAGE);
        let _ = &pages[PAGE - 1..PAGE + 1];
    }

    /// Two images that take bytes from each other hold what two plain byte
    /// arrays hold, whatever they share.
    #[test]
    fn the_pages_are_two_byte_arrays() {
        let mut pages_shared = 0;
        for seed in 0..200 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let mut pages = [Pages::default(), Pages::default()];
            let mut plain = [Vec::new(), Vec::new()];
            for step in 0..80 {
                let on = rng.random_range(0..2_usize);
                let len = plain[on].len();
                match rng.random_range(0..6) {
                    0 if rng.random_bool(0.3) => {
                        let len = rng.random_range(0..3 * PAGE);
                        pages[on].truncate(len);
                        plain[on].truncate(len);
                    }
                    0 => {
                        let len = rng.random_range(0..3 * PAGE);
                        pages[on].resize(len);
                        plain[on].resize(len, 0);
                    }
                    1 | 2 if len > 0 => {
                        let start = rng.random_range(0..len);
                        let end = rng.random_range(start..=len);
                        // Few values, so that two writes often agree.
                        let data = vec![rng.random_range(0..3_u8); end - start];
                        pages[on].write(start, &data);
                        plain[on][start..end].copy_from_slice(&data);
                    }
                    3 if len > 0 => {
                        let at = rng.random_range(0..len);
                        pages[on][at] ^= 1;
                        plain[on][at] ^= 1;
                    }
                    4 => {
                        let [one, two] = &mut pages;
                        let (to, from) = if on == 0 { (one, &*two) } else { (two, &*one) };
                        let end = to.len().min(from.len());
                        let bytes = plain[1 - on].clone();
                        for start in (0..end).step_by(SECTOR_SIZE) {
                            let range = start..end.min(start + SECTOR_SIZE);
                            if rng.random_bool(0.9) {
                                to.take(from, range.clone());
                                plain[on][range.clone()].copy_from_slice(&bytes[range]);
                            }
                        }
                    }
                    _ => {
                        pages[on] = pages[1 - on].clone();
                        plain[on] = plain[1 - on].clone();
                    }
                }
                for (pages, plain) in pages.iter().zip(&plain) {
                    assert_eq!(pages.len(), plain.len(), "seed {seed}, step {step}");
                    assert!(pages.to_vec() == *plain, "seed {seed}, step {step}");
                    let end = plain.len() % PAGE;
                    let past = pages.pages.last().filter(|_| end > 0);
                    assert!(past.is_none_or(|page| page[end..].iter().all(|byte| *byte == 0)));
                }
                pages_shared += shared(&pages[0], &pages[1]);
            }
        }
        assert!(pages_shared > 0);
    }
}
