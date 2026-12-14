#![cfg(all(feature = "memory-profiling", target_os = "linux"))]
//! A thread whose only hook calls before teardown are unsampled allocations
//! must still register the TLS-teardown guard. Otherwise a free late in the
//! thread's TLS teardown, after `sdd` destroyed its collector, panics inside
//! `dealloc` and aborts the process. The test frees a sampled block, so it can
//! also check that the free is accounted.
//!
//! The thread is started with `pthread_create`, as foreign code starts the
//! threads it calls Rust on. A std thread cannot show this: it frees its boxed
//! start closure on itself before teardown, and that free registers the guard.

use dial9_core::buffer::MemoryBuffer;
use dial9_core::recorder::recorder;
use dial9_core::test_util::drain_encoded_batches;
use dial9_perf_self_profile::memory_profiling::{
    Dial9Allocator, MemoryProfiler, MemoryProfilingConfig,
};
use dial9_trace_format::decoder::Decoder;
use serde_json::Value;
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::Mutex;

#[global_allocator]
static ALLOC: Dial9Allocator = Dial9Allocator::system();

/// The sampled block, handed to the thread without a hooked free.
static SAMPLED: Mutex<Option<Vec<u8>>> = Mutex::new(None);

thread_local! {
    /// First TLS the thread registers, so it is destroyed last, after `sdd`'s.
    static FREE_AT_EXIT: FreeAtExit = const { FreeAtExit(Cell::new(None)) };
}

struct FreeAtExit(Cell<Option<Vec<u8>>>);

impl Drop for FreeAtExit {
    fn drop(&mut self) {
        drop(self.0.take());
    }
}

extern "C" fn alloc_only_thread(_: *mut c_void) -> *mut c_void {
    let sampled = SAMPLED.lock().expect("sampled block").take();
    FREE_AT_EXIT.with(|f| f.0.set(sampled));
    // `sdd`'s collector TLS, registered as an application's own `scc` use
    // does. The collector arena already exists, so this allocates nothing.
    drop(scc::Guard::new());
    // The thread's only hook call before teardown: a 1-byte allocation that
    // a 1 MiB mean gap leaves unsampled (sampled about once in 10^6 runs),
    // and that is never freed.
    std::mem::forget(std::hint::black_box(Box::new(0u8)));
    std::ptr::null_mut()
}

#[test]
fn sampled_free_after_sdd_teardown_on_an_alloc_only_thread() {
    // Paused so the flush thread doesn't drain: the test drains, so it must be
    // the only consumer of the late free. The allocator hooks run either way.
    let rec = recorder(MemoryBuffer::new(1 << 20).expect("memory buffer"))
        .paused()
        .build();
    let _guard = MemoryProfiler::from_config(
        MemoryProfilingConfig::builder()
            .sample_rate_bytes(1 << 20)
            .track_liveset(true)
            .build(),
    )
    .install(rec.handle().clone())
    .expect("memory profiler install");

    // 64 MiB of untouched capacity against a 1 MiB mean gap: sampled unless an
    // e^-64 event occurs.
    let sampled: Vec<u8> = Vec::with_capacity(64 << 20);
    let addr = sampled.as_ptr() as u64;
    *SAMPLED.lock().expect("sampled block") = Some(sampled);
    // Allocate the collector arena here, so the thread's collector takes a
    // slot in it instead of making a second hooked allocation.
    drop(scc::Guard::new());

    let mut thread: libc::pthread_t = 0;
    // SAFETY: `alloc_only_thread` has the signature pthread expects, takes no
    // argument, and the thread is joined before the test returns.
    let rc = unsafe {
        libc::pthread_create(
            &mut thread,
            std::ptr::null(),
            alloc_only_thread,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "pthread_create");
    // SAFETY: `thread` was created above and is joined exactly once.
    let rc = unsafe { libc::pthread_join(thread, std::ptr::null_mut()) };
    assert_eq!(rc, 0, "pthread_join, including TLS teardown");

    let shared = rec.shared().expect("live recorder");
    shared.flush_sources();
    let mut sampled_alloc = false;
    let mut freed = false;
    for bytes in drain_encoded_batches(shared) {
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
        "the 64 MiB allocation must be sampled, or the late free has nothing to account"
    );
    assert!(
        freed,
        "the late free must be accounted through the shutdown drain"
    );
}
