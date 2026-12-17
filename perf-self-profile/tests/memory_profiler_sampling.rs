#![cfg(all(feature = "memory-profiling", target_os = "linux"))]

use dial9_core::buffer::MemoryBuffer;
use dial9_core::recorder::recorder;
use dial9_core::test_util::drain_encoded_batches;
use dial9_core::thread::current_tid;
use dial9_perf_self_profile::memory_profiling::{
    Dial9Allocator, MemoryProfiler, MemoryProfilingConfig,
};
use dial9_trace_format::decoder::Decoder;
use serde_json::Value;
use std::hint::black_box;

#[global_allocator]
static ALLOC: Dial9Allocator = Dial9Allocator::system();

#[test]
fn sample_rate_one_records_every_huge_allocation() {
    const SIZE: usize = 1 << 30;
    const COUNT: usize = 16;

    let rec = recorder(MemoryBuffer::new(1 << 20).expect("memory buffer"))
        .manual_flush()
        .build();
    let _guard = MemoryProfiler::from_config(
        MemoryProfilingConfig::builder()
            .sample_rate_bytes(1)
            .build(),
    )
    .install(rec.handle().clone())
    .expect("memory profiler install");

    let tid = std::thread::spawn(|| {
        for _ in 0..COUNT {
            // Reserve the address range without zeroing or touching a GiB.
            let allocation = Box::<[u8]>::new_uninit_slice(black_box(SIZE));
            black_box(&allocation);
        }
        current_tid()
    })
    .join()
    .expect("allocation thread");

    let shared = rec.shared().expect("live recorder");
    shared.flush_sources();
    let mut allocations = 0;
    for bytes in drain_encoded_batches(shared) {
        Decoder::new(&bytes)
            .expect("trace header")
            .for_each_event(|raw| {
                let event: Value = raw.deserialize().expect("decode event");
                if event["event"] == "AllocEvent" && event["tid"] == tid && event["size"] == SIZE {
                    allocations += 1;
                }
            })
            .expect("decode trace");
    }
    assert_eq!(allocations, COUNT, "every allocation must be sampled");
}
