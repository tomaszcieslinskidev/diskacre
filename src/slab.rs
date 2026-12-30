//! Append-only blocks that many threads fill while a tree reads them.
//!
//! Blocks never move, so a slot keeps its address. The slab only hands out raw
//! pointers. Its users decide who may write a slot, see `tree::Arena`.

use std::alloc::{Layout, handle_alloc_error};
use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualAlloc2, VirtualFree,
};

/// Asks for 64 KiB pages, see `VirtualAlloc2`. Missing in `windows-sys`.
const MEM_64K_PAGES: u32 = 0x2040_0000;

/// Takes zeroed memory straight from the system, which adds pages only when
/// they are touched. Pages of 64 KiB make a scan of millions of files stop for
/// new memory 16 times less often. Windows treats them as a hint, and where it
/// refuses them ordinary pages do. Returns null when there is no memory.
fn map(size: usize) -> *mut u8 {
    const KIND: u32 = MEM_RESERVE | MEM_COMMIT;
    // SAFETY: no address, process or extra parameters are passed. The size of
    // a request for large pages must be a multiple of the page.
    unsafe {
        let mut data = ptr::null_mut();
        if size.is_multiple_of(64 * 1024) {
            data = VirtualAlloc2(
                ptr::null_mut(),
                ptr::null(),
                size,
                KIND | MEM_64K_PAGES,
                PAGE_READWRITE,
                ptr::null_mut(),
                0,
            );
        }
        if data.is_null() {
            data = VirtualAlloc(ptr::null(), size, KIND, PAGE_READWRITE);
        }
        data.cast()
    }
}

/// Types for which all-zero memory is a valid value that needs no drop.
///
/// # Safety
/// Implementors must accept the all-zero bit pattern and must not own anything.
pub(crate) unsafe trait Zeroed {}

// SAFETY: a plain integer.
unsafe impl Zeroed for u16 {}

pub(crate) struct Slab<T, const BITS: u32> {
    blocks: Box<[AtomicPtr<T>]>,
    owns: PhantomData<T>,
}

// SAFETY: the slab owns plain memory. Access to the slots goes through raw
// pointers whose users provide the synchronization.
unsafe impl<T: Send, const BITS: u32> Send for Slab<T, BITS> {}
unsafe impl<T: Send + Sync, const BITS: u32> Sync for Slab<T, BITS> {}

impl<T: Zeroed, const BITS: u32> Slab<T, BITS> {
    pub(crate) const BLOCK: usize = 1 << BITS;

    /// Creates an empty slab for indices below `slots`.
    pub(crate) fn new(slots: usize) -> Self {
        let blocks = slots.div_ceil(Self::BLOCK);
        Self {
            blocks: (0..blocks).map(|_| AtomicPtr::default()).collect(),
            owns: PhantomData,
        }
    }

    fn layout() -> Layout {
        Layout::array::<T>(Self::BLOCK).expect("slab block layout")
    }

    /// Provides zeroed memory for the blocks of `range`.
    ///
    /// Callers serialize this with their own lock.
    pub(crate) fn provide(&self, range: std::ops::Range<usize>) {
        if range.is_empty() {
            return;
        }
        for block in &self.blocks[range.start >> BITS..=(range.end - 1) >> BITS] {
            if block.load(Ordering::Acquire).is_null() {
                let data = map(Self::layout().size()).cast::<T>();
                if data.is_null() {
                    handle_alloc_error(Self::layout());
                }
                block.store(data, Ordering::Release);
            }
        }
    }

    /// Address of a slot in a block provided earlier.
    #[inline]
    pub(crate) fn at(&self, index: usize) -> *mut T {
        let block = self.blocks[index >> BITS].load(Ordering::Acquire);
        assert!(!block.is_null(), "slab slot {index} was never provided");
        // SAFETY: the masked offset stays inside the block.
        unsafe { block.add(index & (Self::BLOCK - 1)) }
    }

    pub(crate) fn capacity(&self) -> usize {
        let used = |block: &&AtomicPtr<T>| !block.load(Ordering::Relaxed).is_null();
        self.blocks.iter().filter(used).count() * Self::BLOCK
    }
}

impl<T, const BITS: u32> Drop for Slab<T, BITS> {
    fn drop(&mut self) {
        for block in &mut self.blocks {
            let data = *block.get_mut();
            if !data.is_null() {
                // SAFETY: the start of a mapping made by `map`, released once.
                unsafe { VirtualFree(data.cast(), 0, MEM_RELEASE) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_zeroed_stable_and_provided_once() {
        let slab: Slab<u16, 3> = Slab::new(20);
        slab.provide(0..0);
        assert_eq!(slab.capacity(), 0);
        slab.provide(6..9);
        assert_eq!(slab.capacity(), 16);
        let first = slab.at(7);
        // SAFETY: provided above and not shared.
        unsafe {
            assert_eq!((*slab.at(7), *slab.at(8)), (0, 0));
            *slab.at(7) = 5;
        }
        slab.provide(0..20);
        assert_eq!(slab.capacity(), 24);
        assert_eq!(slab.at(7), first);
        // SAFETY: as above.
        assert_eq!(unsafe { *slab.at(7) }, 5);
    }

    #[test]
    #[should_panic(expected = "never provided")]
    fn missing_blocks_are_refused() {
        let slab: Slab<u16, 3> = Slab::new(20);
        slab.at(0);
    }
}
