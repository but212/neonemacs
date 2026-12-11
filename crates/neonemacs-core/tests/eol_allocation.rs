use neonemacs_core::{Doc, Eol, EolStreamDecoder};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ptr;

thread_local! {
    static ALLOCATION_LIMIT: Cell<usize> = const { Cell::new(usize::MAX) };
}

struct CappedAllocator;

// The cap only rejects requests; all successful allocations belong to System.
unsafe impl GlobalAlloc for CappedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ALLOCATION_LIMIT
            .try_with(|limit| layout.size() > limit.get())
            .unwrap_or(false)
        {
            return ptr::null_mut();
        }
        // SAFETY: This forwards the original layout under GlobalAlloc's contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: All successful allocations were obtained from System.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CappedAllocator = CappedAllocator;

#[test]
fn dense_crlf_chunk_decodes_under_an_allocation_cap() {
    let mut raw = [b'\n'; 64 * 1024];
    for byte in raw.iter_mut().step_by(2) {
        *byte = b'\r';
    }

    ALLOCATION_LIMIT.with(|limit| limit.set(48 * 1024));
    let decoded = EolStreamDecoder::new()
        .try_push_chunk(&raw)
        .and_then(EolStreamDecoder::try_finish);
    ALLOCATION_LIMIT.with(|limit| limit.set(usize::MAX));

    let (doc, eol) = decoded.expect("dense CRLF fits within the allocation cap");
    assert_eq!(doc, Doc::from_bytes(&[b'\n'; 32 * 1024]));
    assert_eq!(eol, Some(Eol::Crlf));
}
