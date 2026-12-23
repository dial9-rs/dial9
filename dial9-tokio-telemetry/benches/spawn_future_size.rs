//! Wall-clock cost of spawning a future, by the future's size in bytes.
//!
//! Spawning moves a future by value through the spawn functions, into the
//! task, and through tokio's task-stage writes, so large futures are copied
//! several times per task. Each iteration spawns one task and awaits it, from
//! a task on a dial9-attached multi-thread runtime. The future holds a buffer
//! of the given size across one yield, so it is polled twice.
//!
//! Variants, for each size:
//! - `tokio`: plain `tokio::spawn`.
//! - `tokio_boxed`: `tokio::spawn(Box::pin(future))`, the future boxed by hand.
//! - `dial9`: `dial9_tokio_telemetry::telemetry::spawn`.
//! - `dial9_boxed`: the same, with the future boxed by hand.
//!
//! tokio boxes futures larger than 16 KiB on its own in release builds, which
//! is why the 32 KiB case is included.
//!
//! Usage:
//!   cargo bench -p dial9-tokio-telemetry --bench spawn_future_size

use criterion::measurement::WallTime;
use criterion::{BenchmarkGroup, BenchmarkId, Criterion, criterion_group, criterion_main};
use dial9_tokio_telemetry::telemetry::{
    Dial9HandleTokioExt, MemoryBuffer, TokioAttachOptions, block_on, recorder, spawn,
};
use std::hint::black_box;
use std::time::{Duration, Instant};

/// Holds `N` bytes across a yield, so they are part of the future.
async fn sized<const N: usize>() {
    let buf = black_box([7u8; N]);
    tokio::task::yield_now().await;
    black_box(&buf);
}

/// Benches each variant for `sized::<N>`, labelled with the future's size.
fn bench_size<const N: usize>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    runtime: &tokio::runtime::Runtime,
) {
    let size = std::mem::size_of_val(&sized::<N>());
    macro_rules! variant {
        ($name:literal, $spawn:expr) => {
            // Each sample is `iters` sequential spawn-and-await round trips.
            group.bench_with_input(BenchmarkId::new($name, size), &size, |b, _| {
                b.iter_custom(|iters| {
                    block_on(runtime, async move {
                        let start = Instant::now();
                        for _ in 0..iters {
                            $spawn.await.unwrap();
                        }
                        start.elapsed()
                    })
                })
            });
        };
    }
    variant!("tokio", tokio::spawn(sized::<N>()));
    variant!("tokio_boxed", tokio::spawn(Box::pin(sized::<N>())));
    variant!("dial9", spawn(sized::<N>()));
    variant!("dial9_boxed", spawn(Box::pin(sized::<N>())));
}

fn bench_spawn_future_size(c: &mut Criterion) {
    // Task tracking on, as in production, so dial9's spawns are instrumented.
    let recorder = recorder(MemoryBuffer::new(64 * 1024 * 1024).unwrap()).build();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all().worker_threads(8);
    let runtime = recorder
        .handle()
        .attach_tokio_runtime(
            builder,
            TokioAttachOptions::builder()
                .task_tracking_enabled(true)
                .build(),
        )
        .unwrap();

    let mut group = c.benchmark_group("spawn_future_size");
    group.measurement_time(Duration::from_secs(5));
    bench_size::<64>(&mut group, &runtime);
    bench_size::<1024>(&mut group, &runtime);
    bench_size::<2048>(&mut group, &runtime);
    bench_size::<4096>(&mut group, &runtime);
    bench_size::<8192>(&mut group, &runtime);
    // Below tokio's own 16 KiB box threshold, even with dial9's wrapper.
    bench_size::<16000>(&mut group, &runtime);
    bench_size::<32768>(&mut group, &runtime);
    group.finish();

    drop(runtime);
    recorder.graceful_shutdown(Duration::from_secs(5));
}

criterion_group!(benches, bench_spawn_future_size);
criterion_main!(benches);
