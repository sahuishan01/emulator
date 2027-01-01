//! Memory for the guest's backings. A block is either on the heap or a part of
//! one memory file, which can then be mapped a second time where the guest
//! expects it. Blocks are used through checked copies only: no reference to
//! their bytes exists, because guest code may change them at any time.
#![deny(unsafe_op_in_unsafe_fn)]
mod file;

pub use file::{File, Place};
use std::{marker::PhantomData, ptr::NonNull, rc::Rc};

enum Owner {
    Heap,
    File(Rc<File>, u64),
}
/// Bytes of a fixed length that belong to one thread.
pub struct Block {
    start: NonNull<u8>,
    length: usize,
    owner: Owner,
    /// Neither `Send` nor `Sync`.
    thread: PhantomData<*mut u8>,
}
impl std::fmt::Debug for Block {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Block({} bytes)", self.length)
    }
}
impl Block {
    /// Keeps the bytes where they are.
    pub fn heap(bytes: Vec<u8>) -> Self {
        let bytes = Box::leak(bytes.into_boxed_slice());
        Self {
            length: bytes.len(),
            start: NonNull::from(bytes).cast(),
            owner: Owner::Heap,
            thread: PhantomData,
        }
    }
    /// Copies the bytes into the file, or returns them if it is full. Pages
    /// of zeros are left out, as new ones are zero already.
    pub fn file(file: &Rc<File>, bytes: Vec<u8>) -> Result<Self, Vec<u8>> {
        let Some((offset, start)) = file.take(bytes.len()) else {
            return Err(bytes);
        };
        let block = Self {
            start,
            length: bytes.len(),
            owner: Owner::File(Rc::clone(file), offset),
            thread: PhantomData,
        };
        for (at, page) in bytes.chunks(file::PAGE).enumerate() {
            if page.iter().any(|&b| b != 0) {
                block.write(at * file::PAGE, page);
            }
        }
        Ok(block)
    }
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    /// Where it is in the memory file, if it is there.
    pub fn place(&self) -> Option<Place> {
        match &self.owner {
            Owner::Heap => None,
            Owner::File(file, offset) => Some(file.place(*offset)),
        }
    }
    /// Panics if the range is not inside the block, like a slice does.
    #[inline(always)]
    fn at(&self, offset: usize, length: usize) -> *mut u8 {
        assert!(
            offset <= self.length && length <= self.length - offset,
            "range outside of a block"
        );
        // SAFETY: `offset` was just checked to be inside the allocation.
        unsafe { self.start.as_ptr().add(offset) }
    }
    #[inline]
    pub fn read(&self, offset: usize, output: &mut [u8]) {
        let from = self.at(offset, output.len());
        // SAFETY: the range is inside the block, which lives as long as
        // `self`. `output` is an exclusive borrow, and nothing ever borrows a
        // block's bytes, so they cannot overlap.
        unsafe { from.copy_to_nonoverlapping(output.as_mut_ptr(), output.len()) }
    }
    #[inline]
    pub fn write(&self, offset: usize, input: &[u8]) {
        let to = self.at(offset, input.len());
        // SAFETY: as in `read`. The block belongs to this thread, so nothing
        // else accesses it now.
        unsafe { to.copy_from_nonoverlapping(input.as_ptr(), input.len()) }
    }
    #[inline(always)]
    pub fn load<const N: usize>(&self, offset: usize) -> [u8; N] {
        // SAFETY: the range is inside the block, and any bytes are a valid
        // array of bytes, which has no alignment.
        unsafe { self.at(offset, N).cast::<[u8; N]>().read() }
    }
    #[inline(always)]
    pub fn store<const N: usize>(&self, offset: usize, input: [u8; N]) {
        // SAFETY: as in `load`.
        unsafe { self.at(offset, N).cast::<[u8; N]>().write(input) }
    }
}
impl Drop for Block {
    fn drop(&mut self) {
        match &self.owner {
            Owner::Heap => {
                let bytes = std::ptr::slice_from_raw_parts_mut(self.start.as_ptr(), self.length);
                // SAFETY: `heap` leaked exactly this box, and this is the only
                // place that takes it back.
                drop(unsafe { Box::from_raw(bytes) });
            }
            Owner::File(file, offset) => file.give_back(*offset, self.length),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn both(bytes: &[u8]) -> Vec<Block> {
        let file = File::new(1 << 20).expect("memory file");
        vec![
            Block::heap(bytes.to_vec()),
            Block::file(&file, bytes.to_vec()).unwrap(),
        ]
    }
    #[test]
    fn blocks_keep_what_is_written() {
        let bytes: Vec<u8> = (0..10_000).map(|i| i as u8).collect();
        for block in both(&bytes) {
            let mut all = vec![0; bytes.len()];
            block.read(0, &mut all);
            assert_eq!(all, bytes);
            block.store(4093, 0x1122_3344_5566_7788_u64.to_le_bytes());
            assert_eq!(u64::from_le_bytes(block.load(4093)), 0x1122_3344_5566_7788);
            block.write(9_999, &[7]);
            assert_eq!(block.load(9_999), [7]);
            block.read(10_000, &mut []);
        }
    }
    #[test]
    fn nothing_outside_of_a_block_can_be_reached() {
        for block in both(&[1; 100]) {
            for (offset, length) in [(100, 1), (99, 2), (usize::MAX, 1), (101, 0)] {
                let read = std::panic::AssertUnwindSafe(|| {
                    block.read(offset, &mut vec![0; length]);
                });
                assert!(std::panic::catch_unwind(read).is_err(), "{offset} {length}");
            }
        }
    }
    #[test]
    fn freed_places_are_used_again_and_are_zero() {
        let file = File::new(4 * file::PAGE).unwrap();
        let all = Block::file(&file, vec![9; 4 * file::PAGE]).unwrap();
        // It is full, and the bytes come back.
        assert_eq!(Block::file(&file, vec![5; 3]).unwrap_err(), [5; 3]);
        drop(all);
        let parts: Vec<_> = (0..4)
            .map(|_| Block::file(&file, vec![0; 1]).unwrap())
            .collect();
        for part in &parts {
            assert_eq!(part.load(0), [0]);
        }
        let mut offsets: Vec<_> = parts.iter().map(|p| p.place().unwrap().offset).collect();
        offsets.dedup();
        assert_eq!(offsets.len(), 4);
        // Neighbours grow together again, in any order.
        let mut parts = parts;
        parts.swap(0, 2);
        drop(parts);
        Block::file(&file, vec![1; 4 * file::PAGE]).unwrap();
    }
}
