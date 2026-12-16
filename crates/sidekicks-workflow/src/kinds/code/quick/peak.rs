//! `QuickJS` reports current use. Keep the high-water mark as allocations pass through its own
//! Rust allocator, so the gate sees a peak even when a program frees its largest array early.

use std::cell::Cell;
use std::rc::Rc;

use rquickjs::allocator::{Allocator, RustAllocator};

/// The runtime's Rust allocator with a peak shared only within the step's thread.
pub(super) struct Measured {
    current: usize,
    peak: Rc<Cell<usize>>,
}

impl Measured {
    /// Starts measuring before the runtime allocates its first block.
    pub(super) fn new(peak: Rc<Cell<usize>>) -> Self {
        Self { current: 0, peak }
    }

    #[expect(
        unsafe_code,
        reason = "a live allocation's size is read through RustAllocator"
    )]
    fn record(&mut self, allocated: *mut u8, replaced: usize) -> *mut u8 {
        if !allocated.is_null() {
            // SAFETY: the allocation just succeeded through RustAllocator.
            let bytes = unsafe { RustAllocator::usable_size(allocated) };
            self.current = self.current - replaced + bytes;
            self.peak.set(self.peak.get().max(self.current));
        }
        allocated
    }
}

#[expect(
    unsafe_code,
    reason = "the allocated block is only read through its own allocator"
)]
// SAFETY: all allocation, alignment and size operations use RustAllocator unchanged. A failed
// allocation preserves the old pointer and its accounting.
unsafe impl Allocator for Measured {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        self.record(RustAllocator.alloc(size), 0)
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        self.record(RustAllocator.calloc(count, size), 0)
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        // SAFETY: the caller hands back a block allocated by this allocator, still live.
        unsafe {
            self.current -= RustAllocator::usable_size(ptr);
            RustAllocator.dealloc(ptr);
        }
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        // SAFETY: the caller hands back a live block. Read its size before reallocating it.
        let old = unsafe { RustAllocator::usable_size(ptr) };
        // SAFETY: ownership of that same live block passes to the same allocator.
        self.record(unsafe { RustAllocator.realloc(ptr, new_size) }, old)
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        // SAFETY: the caller supplies a live block from this allocator.
        unsafe { RustAllocator::usable_size(ptr) }
    }
}
