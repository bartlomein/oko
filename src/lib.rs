pub mod connected;
pub mod context;
pub mod diagnostics;
pub mod floor;
pub mod investigate;
pub mod jev_log;
pub mod lupa;
pub mod navigation;
pub mod prefetch;
pub mod preview;
pub mod rails;
pub mod ranking;
pub mod search;
pub mod search_cache;
pub mod split;
pub mod stemmer;
pub mod usages;

pub use ranking::{
    ItemRanking, RankCallStats, RankItem, RankOptions, RankedItem, RankingIntent, TokenUsage,
    parse_items, rank_items,
};

/// Counts the heap bytes the unit tests hold, for the memory diagnostics.
#[cfg(test)]
pub(crate) mod live_heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LIVE: AtomicUsize = AtomicUsize::new(0);
    struct Counting;
    // SAFETY: every call is passed on to the system allocator unchanged.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            unsafe { System.dealloc(pointer, layout) }
        }
        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            LIVE.fetch_add(size, Ordering::Relaxed);
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            unsafe { System.realloc(pointer, layout, size) }
        }
    }
    #[global_allocator]
    static ALLOCATOR: Counting = Counting;
    /// Bytes asked of the allocator and not given back, in this process.
    pub fn bytes() -> usize {
        LIVE.load(Ordering::Relaxed)
    }
}
