//! An allocator that counts, for programs that measure memory. Nothing uses it unless
//! they name it as their global allocator.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

/// The heap of one thread, in the bytes that were asked for. What the allocator adds to
/// each block is not in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Heap {
    /// Bytes and blocks allocated and not yet freed. A thread that frees what another one
    /// allocated goes below zero, so differences of one thread's work are what count.
    pub bytes: isize,
    pub blocks: isize,
    /// The most `bytes` since the last [`reset_peak`].
    pub peak: isize,
}

thread_local! {
    // Constant and without a destructor, so that the allocator may use it at any time.
    static HEAP: Cell<Heap> = const { Cell::new(Heap { bytes: 0, blocks: 0, peak: 0 }) };
}

/// What this thread has on the heap. All zero unless [`Counting`] is the global allocator.
pub fn heap() -> Heap {
    HEAP.get()
}

pub fn reset_peak() {
    let mut heap = HEAP.get();
    heap.peak = heap.bytes;
    HEAP.set(heap);
}

fn count(bytes: isize, blocks: isize) {
    let mut heap = HEAP.get();
    heap.bytes += bytes;
    heap.blocks += blocks;
    heap.peak = heap.peak.max(heap.bytes);
    HEAP.set(heap);
}

/// The system allocator, counting. No layout is larger than `isize::MAX`.
pub struct Counting;

// SAFETY: every call goes to `System` with the same arguments, and the counting around it
// does not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc`.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            count(layout.size() as isize, 1);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc_zeroed`.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            count(layout.size() as isize, 1);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize), -1);
        // SAFETY: the caller keeps the contract of `dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `realloc`.
        let p = unsafe { System.realloc(ptr, layout, size) };
        if !p.is_null() {
            count(size as isize - layout.size() as isize, 0);
        }
        p
    }
}
