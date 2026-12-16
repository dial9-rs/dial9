#![cfg_attr(not(all(iai_enabled, target_os = "linux")), allow(unused))]

#[cfg(not(all(iai_enabled, target_os = "linux")))]
fn main() {}

#[cfg(target_os = "linux")]
mod bench {
    use dial9_core::buffer::MemoryBuffer;
    use dial9_core::recorder::recorder;
    use dial9_core::recording::Recorder;
    use dial9_core::test_util::drain_encoded_batches;
    use dial9_core::thread::current_tid;
    use dial9_perf_self_profile::memory_profiling::{
        Dial9Allocator, MemoryProfiler, MemoryProfilerGuard, MemoryProfilingConfig,
    };
    use dial9_trace_format::decoder::Decoder;
    use gungraun::{Callgrind, EventKind, LibraryBenchmarkConfig, library_benchmark};
    use serde_json::Value;
    use std::hint::black_box;
    use std::mem::MaybeUninit;

    #[global_allocator]
    static ALLOC: Dial9Allocator = Dial9Allocator::system();

    const ALLOCATIONS: usize = 16;

    struct Harness {
        _guard: MemoryProfilerGuard,
        recorder: Recorder,
        size: usize,
        tid: u32,
        allocations: [Option<Box<[MaybeUninit<u8>]>>; ALLOCATIONS + 1],
    }

    fn setup(size: usize) -> Harness {
        let rec = recorder(MemoryBuffer::new(1 << 20).expect("memory buffer"))
            .manual_flush()
            .build();
        let guard = MemoryProfiler::from_config(
            MemoryProfilingConfig::builder()
                .sample_rate_bytes(1)
                .build(),
        )
        .install(rec.handle().clone())
        .expect("memory profiler install");
        let mut harness = Harness {
            _guard: guard,
            recorder: rec,
            size,
            tid: current_tid(),
            allocations: [const { None }; ALLOCATIONS + 1],
        };
        harness.allocations[0] = Some(allocate(size));
        harness
    }

    fn allocate(size: usize) -> Box<[MaybeUninit<u8>]> {
        let allocation = Box::<[u8]>::new_uninit_slice(black_box(size));
        black_box(&allocation);
        allocation
    }

    fn teardown(harness: Harness) {
        let shared = harness.recorder.shared().expect("live recorder");
        shared.flush_sources();
        // Live blocks keep unrelated allocations from reusing these addresses.
        let allocations = harness
            .allocations
            .map(|allocation| allocation.expect("benchmark allocation"));
        let mut counts = [0; ALLOCATIONS + 1];
        for bytes in drain_encoded_batches(shared) {
            Decoder::new(&bytes)
                .expect("trace header")
                .for_each_event(|raw| {
                    let event: Value = raw.deserialize().expect("decode event");
                    if event["event"] == "AllocEvent"
                        && event["tid"] == harness.tid
                        && let Some(index) = allocations
                            .iter()
                            .position(|allocation| event["addr"] == allocation.as_ptr() as u64)
                    {
                        assert_eq!(event["size"], harness.size);
                        counts[index] += 1;
                    }
                })
                .expect("decode trace");
        }
        assert_eq!(
            counts,
            [1; ALLOCATIONS + 1],
            "warm-up and measured allocations"
        );
    }

    #[library_benchmark(
        config = LibraryBenchmarkConfig::default()
            .tool(Callgrind::default().hard_limits([(EventKind::Ir, 1_000_000)]))
    )]
    #[bench::small(args = (64), setup = setup, teardown = teardown)]
    #[bench::large(args = (1 << 20), setup = setup, teardown = teardown)]
    fn sampled_allocations(mut harness: Harness) -> Harness {
        for allocation in &mut harness.allocations[1..] {
            *allocation = Some(allocate(harness.size));
        }
        harness
    }

    gungraun::library_benchmark_group!(
        name = sampling;
        benchmarks = sampled_allocations
    );
}

#[cfg(all(iai_enabled, target_os = "linux"))]
use bench::sampling;

#[cfg(all(iai_enabled, target_os = "linux"))]
gungraun::main!(library_benchmark_groups = sampling);
