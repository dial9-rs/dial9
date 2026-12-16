#![cfg(all(feature = "memory-profiling", target_os = "linux"))]
//! A thread whose only hook calls are frees of never-sampled blocks must still
//! register the TLS-teardown guard. Otherwise a sampled block freed late in
//! the thread's TLS teardown reaches `scc` after `sdd` destroyed its collector,
//! which panics inside `dealloc` and aborts the process.

use dial9_core::buffer::DiskBuffer;
use dial9_core::recorder::recorder;
use dial9_perf_self_profile::memory_profiling::{
    Dial9Allocator, MemoryProfiler, MemoryProfilingConfig,
};
use dial9_trace_format::decoder::Decoder;
use serde_json::Value;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    /// Routes this thread's allocator calls through the profiler. No
    /// destructor, so it stays readable during TLS teardown.
    static PROFILED: Cell<bool> = const { Cell::new(false) };

    /// First TLS the worker registers, so it is destroyed last, after `sdd`'s.
    static FREE_AT_EXIT: FreeAtExit = const { FreeAtExit(Cell::new(None)) };
}

struct FreeAtExit(Cell<Option<Vec<u8>>>);

impl Drop for FreeAtExit {
    fn drop(&mut self) {
        PROFILED.with(|p| p.set(true));
        drop(self.0.take());
        PROFILED.with(|p| p.set(false));
    }
}

struct Routed;

#[global_allocator]
static ALLOC: Routed = Routed;

// Only the calls the scenario routes reach the profiler, so the worker never
// samples and its hook calls are exactly the frees below.
unsafe impl GlobalAlloc for Routed {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if PROFILED.with(Cell::get) {
            unsafe { Dial9Allocator::system().alloc(layout) }
        } else {
            unsafe { System.alloc(layout) }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if PROFILED.with(Cell::get) {
            unsafe { Dial9Allocator::system().dealloc(ptr, layout) };
        } else {
            unsafe { System.dealloc(ptr, layout) };
        }
    }
}

#[test]
fn sampled_free_after_sdd_teardown_takes_the_shutdown_path() {
    // Recording, so the 8 MiB allocation below is sampled: a paused recorder
    // samples nothing. The free hooks the scenario relies on run either way.
    // The flush thread drains as it runs, so the test reads the sealed trace
    // after shutdown rather than draining it by hand.
    let dir = tempfile::tempdir().expect("trace directory");
    let writer = DiskBuffer::builder()
        .base_path(dir.path())
        .max_total_size(64 << 20)
        .rotation_period(std::time::Duration::MAX)
        .build()
        .expect("writer");
    let rec = recorder(writer).build();
    let _guard = MemoryProfiler::from_config(
        MemoryProfilingConfig::builder()
            .sample_rate_bytes(64 << 10)
            .track_liveset(true)
            .build(),
    )
    .install(rec.handle().clone())
    .expect("memory profiler install");

    // 8 MiB against a 64 KiB mean gap: sampled unless a e^-128 event occurs.
    PROFILED.with(|p| p.set(true));
    let sampled: Vec<u8> = Vec::with_capacity(8 << 20);
    PROFILED.with(|p| p.set(false));
    let addr = sampled.as_ptr() as u64;
    let unsampled = vec![0u8; 64];

    std::thread::spawn(move || {
        FREE_AT_EXIT.with(|f| f.0.set(Some(sampled)));
        // `sdd`'s collector TLS, registered without the hook, as an
        // application's own `scc` use or the consolidator's liveset access do.
        drop(scc::Guard::new());
        // The worker's only hook call before teardown: a never-sampled free.
        PROFILED.with(|p| p.set(true));
        drop(unsampled);
        PROFILED.with(|p| p.set(false));
    })
    .join()
    .expect("worker thread, including TLS teardown");

    // The shutdown cycle drains the late free still queued in the profiler.
    rec.graceful_shutdown(std::time::Duration::ZERO);
    let mut sampled_alloc = false;
    let mut freed = false;
    let segments = std::fs::read_dir(dir.path())
        .expect("trace directory")
        .map(|entry| entry.expect("trace entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"));
    for path in segments {
        let bytes = std::fs::read(&path).expect("sealed segment");
        Decoder::new(&bytes)
            .expect("trace header")
            .for_each_event(|raw| {
                let event: Value = raw.deserialize().expect("decode event");
                sampled_alloc |= event["event"] == "AllocEvent" && event["addr"] == addr;
                freed |= event["event"] == "FreeEvent" && event["addr"] == addr;
            })
            .expect("decode trace");
    }
    assert!(
        sampled_alloc,
        "the 8 MiB allocation must be sampled, or the late free has nothing to account"
    );
    assert!(
        freed,
        "the late free must be accounted through the shutdown drain"
    );
}
