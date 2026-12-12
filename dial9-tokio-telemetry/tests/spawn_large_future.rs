//! A future large enough for tokio to box spawns through dial9's helpers
//! wherever `tokio::spawn` takes it, at the same allocation cost: dial9 boxes
//! it before wrapping instead of copying it through the stack.

mod common;

use dial9_tokio_telemetry::telemetry::{
    Dial9HandleTokioExt, Dial9TokioHandle, JoinSetExt, TokioAttachOptions, block_on_local,
    recorder, spawn, spawn_in, spawn_local, spawn_local_in,
};
use rstest::rstest;
use std::future::Future;
use std::hint::black_box;
use std::mem::MaybeUninit;
use std::pin::Pin;
use tokio::runtime::LocalRuntime;

/// tokio's default worker stack size.
const WORKER_STACK: usize = 2 * 1024 * 1024;
/// Spawns from a [`WORKER_STACK`] worker through `tokio::spawn`, but overflows
/// it when every helper layer and the first poll copy it onto the stack.
const FUTURE_SIZE: usize = 256 * 1024;

async fn large_future() -> usize {
    // Held across the await, so the future is at least FUTURE_SIZE bytes.
    let buf = MaybeUninit::<[u8; FUTURE_SIZE]>::uninit();
    tokio::task::yield_now().await;
    black_box(&buf);
    FUTURE_SIZE
}

/// Spawns [`large_future`] through one helper and awaits it. Boxed, and one
/// helper per function, so the caller's own frame stays small even unoptimized.
type SpawnCase = fn() -> Pin<Box<dyn Future<Output = usize> + Send>>;

fn via_tokio_spawn() -> Pin<Box<dyn Future<Output = usize> + Send>> {
    Box::pin(async { tokio::spawn(large_future()).await.unwrap() })
}

fn via_spawn() -> Pin<Box<dyn Future<Output = usize> + Send>> {
    Box::pin(async { spawn(large_future()).await.unwrap() })
}

fn via_spawn_in() -> Pin<Box<dyn Future<Output = usize> + Send>> {
    Box::pin(async {
        spawn_in(&tokio::runtime::Handle::current(), large_future())
            .await
            .unwrap()
    })
}

fn via_join_set_spawn_traced() -> Pin<Box<dyn Future<Output = usize> + Send>> {
    Box::pin(async {
        let mut set = tokio::task::JoinSet::new();
        set.spawn_traced(large_future());
        set.join_next().await.unwrap().unwrap()
    })
}

fn via_join_set_spawn_traced_on() -> Pin<Box<dyn Future<Output = usize> + Send>> {
    Box::pin(async {
        let mut set = tokio::task::JoinSet::new();
        set.spawn_traced_on(large_future(), &tokio::runtime::Handle::current());
        set.join_next().await.unwrap().unwrap()
    })
}

#[rstest]
#[case::tokio_spawn(via_tokio_spawn)]
#[case::spawn(via_spawn)]
#[case::spawn_in(via_spawn_in)]
#[case::join_set_spawn_traced(via_join_set_spawn_traced)]
#[case::join_set_spawn_traced_on(via_join_set_spawn_traced_on)]
fn large_future_spawns_from_a_worker(#[case] spawn_case: SpawnCase) {
    let rec = recorder(common::small_mem_writer()).build();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .enable_all()
        .worker_threads(2)
        .thread_stack_size(WORKER_STACK);
    let runtime = rec
        .handle()
        .attach_tokio_runtime(
            builder,
            TokioAttachOptions::builder()
                .task_tracking_enabled(true)
                .build(),
        )
        .expect("build tokio runtime");

    // Spawn from a worker task, whose stack is WORKER_STACK.
    let len = runtime.block_on(async move { tokio::spawn(spawn_case()).await.unwrap() });
    assert_eq!(len, FUTURE_SIZE);
}

/// Spawns [`large_future`] onto a local runtime, from the thread driving it.
type LocalSpawnCase = fn(&LocalRuntime) -> usize;

fn local_via_tokio_spawn_local(runtime: &LocalRuntime) -> usize {
    runtime.block_on(async { tokio::task::spawn_local(large_future()).await.unwrap() })
}

fn local_via_spawn_local(runtime: &LocalRuntime) -> usize {
    runtime.block_on(async { spawn_local(large_future()).await.unwrap() })
}

fn local_via_spawn_local_in(runtime: &LocalRuntime) -> usize {
    let set = tokio::task::LocalSet::new();
    runtime.block_on(set.run_until(async { spawn_local_in(&set, large_future()).await.unwrap() }))
}

fn local_via_block_on_local(runtime: &LocalRuntime) -> usize {
    block_on_local(runtime, large_future())
}

#[rstest]
#[case::tokio_spawn_local(local_via_tokio_spawn_local)]
#[case::spawn_local(local_via_spawn_local)]
#[case::spawn_local_in(local_via_spawn_local_in)]
#[case::block_on_local(local_via_block_on_local)]
fn large_future_spawns_on_a_local_runtime(#[case] spawn_case: LocalSpawnCase) {
    // A local runtime polls its tasks on the thread that drives it, so give
    // that thread a worker's stack.
    let len = std::thread::Builder::new()
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let rec = recorder(common::small_mem_writer()).build();
            let mut builder = tokio::runtime::Builder::new_current_thread();
            builder.enable_all();
            let runtime = rec
                .handle()
                .attach_tokio_local_runtime(
                    builder,
                    TokioAttachOptions::builder()
                        .task_tracking_enabled(true)
                        .build(),
                )
                .expect("build local runtime");
            spawn_case(&runtime)
        })
        .expect("spawn runtime thread")
        .join()
        .expect("runtime thread");
    assert_eq!(len, FUTURE_SIZE);
}

mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    std::thread_local! {
        static COUNTING: Cell<bool> = const { Cell::new(false) };
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    /// Counts the allocations made on the calling thread while [`during`] runs.
    pub struct Counting;

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // Neither key has a destructor, so both stay usable at thread exit.
            if COUNTING.get() {
                COUNT.set(COUNT.get() + 1);
            }
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    pub fn during<R>(f: impl FnOnce() -> R) -> (R, u64) {
        COUNT.set(0);
        COUNTING.set(true);
        let r = f();
        COUNTING.set(false);
        (r, COUNT.get())
    }
}

#[global_allocator]
static ALLOC: alloc_count::Counting = alloc_count::Counting;

async fn sized_future<const N: usize>() {
    let buf = MaybeUninit::<[u8; N]>::uninit();
    tokio::task::yield_now().await;
    black_box(&buf);
}

/// Fewest allocations `spawn_fn(future)` makes on the calling thread over a
/// few spawns, after a warm-up spawn through the same call site. Taking the
/// fewest ignores a one-off allocation by the recorder's own buffers.
async fn spawn_allocs<F: Future<Output = ()> + Send + 'static>(
    future: impl Fn() -> F,
    spawn_fn: impl Fn(F) -> tokio::task::JoinHandle<()>,
) -> i64 {
    spawn_fn(future()).await.unwrap();
    let mut fewest = i64::MAX;
    for _ in 0..5 {
        let (join, allocs) = alloc_count::during(|| spawn_fn(future()));
        join.await.unwrap();
        fewest = fewest.min(i64::try_from(allocs).expect("allocation count fits in i64"));
    }
    fewest
}

/// Allocations a spawn of an `N`-byte future costs beyond one of a 64-byte
/// future, through `tokio::spawn`, a traced dial9 spawn and an untraced one.
async fn extra_allocs<const N: usize>() -> [i64; 3] {
    let untraced = Dial9TokioHandle::disabled();
    let base = [
        spawn_allocs(sized_future::<64>, |f| tokio::spawn(f)).await,
        spawn_allocs(sized_future::<64>, |f| spawn(f)).await,
        spawn_allocs(sized_future::<64>, |f| untraced.spawn(f)).await,
    ];
    let sized = [
        spawn_allocs(sized_future::<N>, |f| tokio::spawn(f)).await,
        spawn_allocs(sized_future::<N>, |f| spawn(f)).await,
        spawn_allocs(sized_future::<N>, |f| untraced.spawn(f)).await,
    ];
    std::array::from_fn(|i| sized[i] - base[i])
}

type ExtraAllocs = fn() -> Pin<Box<dyn Future<Output = [i64; 3]>>>;

fn boxed_extra_allocs<const N: usize>() -> Pin<Box<dyn Future<Output = [i64; 3]>>> {
    Box::pin(extra_allocs::<N>())
}

/// Whatever the size, a dial9 spawn costs the extra allocations a
/// `tokio::spawn` of the same future costs: a large future is boxed once, by
/// dial9 or by tokio, never by both, and a small one is not boxed by dial9.
/// Just above tokio's release threshold, which dial9 mirrors, this fails if
/// tokio raises it.
#[rstest]
#[case::between_debug_and_release_thresholds(4096, boxed_extra_allocs::<4096>)]
#[case::just_above_release_threshold(16385, boxed_extra_allocs::<16385>)]
#[case::far_above_release_threshold(65536, boxed_extra_allocs::<65536>)]
fn spawn_allocates_like_tokio_spawn(#[case] size: usize, #[case] extra_allocs: ExtraAllocs) {
    let rec = recorder(common::small_mem_writer()).build();
    let runtime = common::attach_current_thread(
        &rec,
        TokioAttachOptions::builder()
            .task_tracking_enabled(true)
            .build(),
    );
    let [tokio, traced, untraced] = runtime.block_on(extra_allocs());
    assert_eq!(traced, tokio, "traced spawn of {size} bytes");
    assert_eq!(untraced, tokio, "untraced spawn of {size} bytes");
}
