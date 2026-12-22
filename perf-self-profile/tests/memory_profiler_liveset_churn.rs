#![cfg(all(feature = "memory-profiling", target_os = "linux"))]
//! Flat alloc/free churn with liveset tracking must not allocate inside the
//! profiler once it has warmed up. A freed block's liveset slot is only
//! reused after `sdd`'s epoch moves on, and the epoch moves only as threads
//! drop `scc` guards. If frees stop pinning guards, removed entries pile up,
//! inserts spill into overflow buckets that each allocate, and lookups walk
//! the chains. The exact count depends on the `scc` version in `Cargo.lock`.

use dial9_core::buffer::MemoryBuffer;
use dial9_core::recorder::recorder;
use dial9_perf_self_profile::memory_profiling::{
    Dial9Allocator, MemoryProfiler, MemoryProfilingConfig, is_installed,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Set while the churn loop runs. Only the test thread is counted:
    /// background threads are off the alloc/free path under test.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

/// The churn calls `Dial9Allocator::system()` and `System` directly, so the
/// global allocator sees only the profiler's own allocations.
struct Counting;

#[global_allocator]
static GLOBAL: Counting = Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.with(Cell::get) {
            ALLOCATIONS.with(|n| n.set(n.get() + 1));
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

const LIVE: usize = 512;
/// One allocation in this many is sampled, about the default 512 KiB rate
/// for 4 KiB blocks. Odd, so sampled blocks move through every slot.
const SAMPLED_EVERY: usize = 127;
const WARMUP: usize = 40_000;
const CYCLES: usize = 360_000;

#[test]
fn flat_churn_does_not_allocate_in_the_profiler() {
    let rec = recorder(MemoryBuffer::new(1 << 20).expect("memory buffer")).build();
    // Rate 1 samples every hooked allocation, so no RNG picks the liveset.
    let _guard = MemoryProfiler::from_config(
        MemoryProfilingConfig::builder()
            .sample_rate_bytes(1)
            .track_liveset(true)
            .build(),
    )
    .install(rec.handle().clone())
    .expect("memory profiler install");
    // A zero count below means something only if the hook samples.
    assert!(
        is_installed() && rec.handle().is_enabled(),
        "the profiler must be sampling"
    );

    // Every 127th allocation goes through the hook and is sampled, so the
    // liveset keeps 4 or 5 entries: it never empties (an emptied liveset
    // frees its array and the next insert allocates a new one) and stays far
    // from filling its 64 minimum slots while it reclaims. The other blocks
    // come from `System` and are freed through the hook, like blocks
    // allocated before sampling.
    let hooked = Dial9Allocator::system();
    let layout = Layout::from_size_align(4096, 16).expect("layout");
    // SAFETY: non-zero size. Every block is freed through `hooked`, which
    // forwards to `System`.
    let alloc = |i: usize| unsafe {
        if i.is_multiple_of(SAMPLED_EVERY) {
            hooked.alloc(layout)
        } else {
            System.alloc(layout)
        }
    };
    let mut blocks: Vec<*mut u8> = (0..LIVE).map(alloc).collect();
    let mut churn = |cycles: usize, start: usize| {
        for i in start..start + cycles {
            let slot = i % LIVE;
            // SAFETY: each block came from `alloc` with `layout`.
            unsafe { hooked.dealloc(blocks[slot], layout) };
            blocks[slot] = alloc(i);
        }
    };
    churn(WARMUP, 0);
    COUNTING.with(|c| c.set(true));
    churn(CYCLES, WARMUP);
    COUNTING.with(|c| c.set(false));
    let allocations = ALLOCATIONS.with(Cell::get);
    for b in blocks {
        // SAFETY: as above.
        unsafe { hooked.dealloc(b, layout) };
    }

    // About 2,800 sampled allocations and frees.
    assert_eq!(
        allocations, 0,
        "the profiler allocated {allocations} times under flat churn; the hook \
         must be allocation-free once warm. Likely cause: removed liveset \
         entries were not reclaimed, so inserts spilled into overflow buckets"
    );
}
