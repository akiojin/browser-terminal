//! What is kept of a string that never ends has a limit (BT-003 FR-91).
//! In a test program of its own: every allocation in it is counted.

use browser_terminal::readers::Readers;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static HELD: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let held = HELD.fetch_add(layout.size(), Relaxed) + layout.size();
        MOST.fetch_max(held, Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Relaxed);
        System.dealloc(at, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_string_that_never_ends_is_not_kept() {
    const PIECE: usize = 64 * 1024;
    let text = vec![b'a'; PIECE];
    let fields = vec![b';'; PIECE];
    for (open, rest) in [(&b"\x1b]0;"[..], &text), (b"\x1b]7;", &text), (b"\x1b]133;C;", &fields), (b"\x1bPq", &text), (b"\x1b_", &text), (b"\x1b[1", &fields)] {
        let mut readers = Readers::default();
        readers.feed(open);
        let before = HELD.load(Relaxed);
        MOST.store(before, Relaxed);
        for _ in 0..64 * 1024 * 1024 / PIECE {
            readers.feed(rest);
        }
        let grew = MOST.load(Relaxed).saturating_sub(before);
        // (The harness's own thread may allocate a little meanwhile.)
        assert!(grew < PIECE, "{}: {grew} bytes more", open.escape_ascii());
    }
}
