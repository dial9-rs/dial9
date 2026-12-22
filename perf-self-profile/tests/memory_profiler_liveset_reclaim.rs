#![cfg(all(feature = "memory-profiling", target_os = "linux"))]
//! The liveset must reuse a removed entry's slot without waiting for the
//! `sdd` epoch to move.
//!
//! Since the free path skips the map for addresses that were never sampled,
//! almost no frees pin an epoch guard, so the epoch can stall for long
//! stretches. A map that keeps removed entries until the epoch has advanced
//! grows with every sampled allocation in the meantime, and every later
//! lookup in the bucket walks the growth. This test freezes the epoch with a
//! guard held on another thread, churns sampled allocations, and checks the
//! profiler's memory stays flat: once beside resident entries (removed slots
//! must be reused), and once with the map emptying on every free (its bucket
//! array must stay put).

use dial9_core::buffer::MemoryBuffer;
use dial9_core::recorder::recorder;
use dial9_perf_self_profile::memory_profiling::{
    Dial9Allocator, MemoryProfiler, MemoryProfilingConfig,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc;

/// Bytes currently held from the system allocator, by anyone.
static HELD: AtomicI64 = AtomicI64::new(0);

struct Counting;

// SAFETY: forwards every call to `System` unchanged; only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            HELD.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            HELD.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        }
        new
    }
}

#[global_allocator]
static ALLOC: Dial9Allocator<Counting> = Dial9Allocator::new(Counting);

/// Big enough that the default 512 KiB sample rate samples nearly every one,
/// while the test's own small allocations are almost never sampled, so the
/// map holds about one entry at a time.
const SIZE: usize = 4 << 20;

/// Sampled allocate-and-free cycles. Each one inserts a liveset entry and
/// removes it; a map that kept removed entries would hold at least 24 bytes
/// for each, so about 500 KB here.
const CYCLES: usize = 20_000;

/// Allowed growth across the churn. One live entry at a time needs well
/// under this.
const MAX_GROWTH: i64 = 64 * 1024;

/// Bytes the system allocator gained across `CYCLES` sampled
/// allocate-and-free cycles, after a warm-up so first-use setup (collector,
/// map buckets) is not counted.
fn churn_growth() -> i64 {
    for _ in 0..1_000 {
        drop(black_box(Box::<[u8]>::new_uninit_slice(SIZE)));
    }
    let before = HELD.load(Ordering::Relaxed);
    for _ in 0..CYCLES {
        // Reserve the range without touching it.
        drop(black_box(Box::<[u8]>::new_uninit_slice(SIZE)));
    }
    HELD.load(Ordering::Relaxed) - before
}

#[test]
fn sampled_churn_does_not_grow_the_liveset_while_the_epoch_is_held() {
    let rec = recorder(MemoryBuffer::new(1 << 20).expect("memory buffer"))
        .manual_flush()
        .build();
    let _profiler =
        MemoryProfiler::from_config(MemoryProfilingConfig::builder().track_liveset(true).build())
            .install(rec.handle().clone())
            .expect("memory profiler install");

    // Hold an epoch guard on another thread for the whole churn, so the
    // epoch cannot advance past it.
    let (pinned_tx, pinned_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let guard = scc::Guard::new();
        pinned_tx.send(()).expect("signal pinned");
        let _ = release_rx.recv();
        drop(guard);
    });
    pinned_rx.recv().expect("guard pinned");

    let (beside_resident, emptying) = std::thread::spawn(|| {
        // Keep a few entries resident, as a running program does, so the map
        // never empties: each cycle removes an entry beside them.
        let resident: Vec<_> = (0..8)
            .map(|_| Box::<[u8]>::new_uninit_slice(SIZE))
            .collect();
        let beside_resident = churn_growth();
        drop(black_box(resident));
        // Now each free empties the map.
        (beside_resident, churn_growth())
    })
    .join()
    .expect("churn thread");

    release_tx.send(()).expect("release guard");
    holder.join().expect("guard holder");

    assert!(
        beside_resident < MAX_GROWTH,
        "{CYCLES} sampled alloc/free cycles beside resident entries grew held \
         memory by {beside_resident} bytes while the epoch was held; removed \
         liveset entries are not being freed"
    );
    assert!(
        emptying < MAX_GROWTH,
        "{CYCLES} sampled alloc/free cycles that each empty the liveset grew \
         held memory by {emptying} bytes while the epoch was held; the map's \
         bucket array is being retired and reallocated"
    );
}
