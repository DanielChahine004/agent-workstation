//! A heap that zeroes what it frees, once the VPN sign-in view has been used: what was typed there and what was shown pass through many
//! buffers (the socket's reader, the parser's scratch, the answer, its compressed copy), some owned by libraries, so each block is
//! wiped as it is freed, whoever owned it. Off, it is the system's allocator. Once on it stays on: a block made during a view may be
//! freed long after. Not covered: the stack, and memory a C library takes by itself.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, Ordering};

static ON: AtomicBool = AtomicBool::new(false);

/// Zero every block freed from now on.
pub fn on() {
    ON.store(true, Ordering::SeqCst);
}

/// The program's allocator (`lib.rs`).
pub struct Wiping;

// SAFETY: every block comes from and goes back to `System` with the layout it was made with; a freed block is written only within it
unsafe impl GlobalAlloc for Wiping {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ON.load(Ordering::Relaxed) {
            ptr.write_bytes(0, layout.size());
            // the pointer escapes, so the zeroes before the free are not removed as dead writes
            std::hint::black_box(ptr);
        }
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !ON.load(Ordering::Relaxed) {
            return System.realloc(ptr, layout, new_size);
        }
        // the system's realloc may move the block and leave the old bytes behind
        let new = System.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
        if !new.is_null() {
            std::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
            self.dealloc(ptr, layout);
        }
        new
    }
}
