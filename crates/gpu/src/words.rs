//! Constants that vertices of one draw have read, by bank and offset.
//!
//! Skinned vertices index dozens of them each, so finding one again has to
//! cost no more than an array access.
use emulator_shader::batch::{lanes, Lanes, Mask, LANES};
use std::cell::RefCell;

const BANKS: u8 = 32;
const PAGE: u32 = 64;
/// Words of the largest bank.
const MOST: u32 = 1 << 14;

struct Page {
    /// One bit for each word.
    known: u64,
    words: [u32; PAGE as usize],
}
type Bank = Vec<Option<Box<Page>>>;

#[derive(Default)]
pub(crate) struct Words(RefCell<Vec<Bank>>);

/// Page and word, unless this place is not one that is kept.
fn place(bank: u8, offset: u32) -> Option<(usize, usize)> {
    let word = offset / 4;
    (bank < BANKS && offset % 4 == 0 && word < MOST)
        .then_some(((word / PAGE) as usize, (word % PAGE) as usize))
}
fn find(bank: &Bank, (page, word): (usize, usize)) -> Option<u32> {
    let page = bank.get(page)?.as_ref()?;
    (page.known >> word & 1 != 0).then(|| page.words[word])
}
impl Words {
    pub fn get(&self, bank: u8, offset: u32) -> Option<u32> {
        find(
            self.0.borrow().get(usize::from(bank))?,
            place(bank, offset)?,
        )
    }
    pub fn insert(&self, bank: u8, offset: u32, value: u32) {
        let Some((page, word)) = place(bank, offset) else {
            return;
        };
        let mut banks = self.0.borrow_mut();
        let bank = usize::from(bank);
        if banks.len() <= bank {
            banks.resize_with(bank + 1, Vec::new);
        }
        let bank = &mut banks[bank];
        if bank.len() <= page {
            bank.resize_with(page + 1, || None);
        }
        let page = bank[page].get_or_insert_with(|| {
            Box::new(Page {
                known: 0,
                words: [0; PAGE as usize],
            })
        });
        page.known |= 1 << word;
        page.words[word] = value;
    }
    /// The word, which `read` is asked for unless it is known. A failure is
    /// not remembered.
    pub fn read(
        &self,
        bank: u8,
        offset: u32,
        read: &dyn Fn(u8, u32) -> Option<u32>,
    ) -> Option<u32> {
        if let Some(word) = self.get(bank, offset) {
            return Some(word);
        }
        let word = read(bank, offset)?;
        self.insert(bank, offset, word);
        Some(word)
    }
    /// As [`Self::read`] for the lanes in `mask`.
    pub fn many(
        &self,
        bank: u8,
        offsets: &Lanes,
        mask: Mask,
        read: &dyn Fn(u8, u32) -> Option<u32>,
    ) -> Option<Lanes> {
        let mut out = [0; LANES];
        let mut missing = 0;
        {
            let banks = self.0.borrow();
            let known = banks.get(usize::from(bank));
            for i in lanes(mask) {
                let word = known.zip(place(bank, offsets[i]));
                match word.and_then(|(bank, place)| find(bank, place)) {
                    Some(word) => out[i] = word,
                    None => missing |= 1 << i,
                }
            }
        }
        for i in lanes(missing) {
            out[i] = self.read(bank, offsets[i], read)?;
        }
        Some(out)
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn each_word_is_read_once_and_failures_are_not_kept() {
        let words = Words::default();
        let (reads, bound) = (Cell::new(0), Cell::new(0x1_0000));
        let read = |bank: u8, offset: u32| {
            reads.set(reads.get() + 1);
            (offset < bound.get()).then_some(u32::from(bank) << 24 | offset)
        };
        let offsets: Lanes = std::array::from_fn(|i| [0, 4, 252, 256, 0xfffc][i % 5]);
        let value = |bank: u32| offsets.map(|o| bank << 24 | o);
        for _ in 0..2 {
            assert_eq!(words.many(3, &offsets, Mask::MAX, &read), Some(value(3)));
            assert_eq!(reads.get(), 5);
        }
        assert_eq!(words.get(3, 8), None);
        assert_eq!(words.get(2, 0), None);
        // Lanes that do not take part are not read.
        bound.set(4);
        assert_eq!(words.many(2, &offsets, 1, &read).unwrap()[0], 2 << 24);
        assert_eq!(reads.get(), 6);
        assert_eq!(words.many(2, &offsets, 3, &read), None);
        assert_eq!(words.read(2, 4, &read), None);
        bound.set(8);
        assert_eq!(words.read(2, 4, &read), Some(2 << 24 | 4));
        assert_eq!(reads.get(), 9);
        // Places without a slot always go to the reader.
        bound.set(u32::MAX);
        for (bank, offset) in [(3, 2), (3, 0x1_0000), (200, 0)] {
            for _ in 0..2 {
                let before = reads.get();
                assert!(words.read(bank, offset, &read).is_some());
                assert_eq!(reads.get(), before + 1);
            }
        }
    }
}
