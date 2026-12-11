//! The CPU profiler must sample every thread of the process, whatever the
//! runtime or instrumentation setting, on either backend.
//!
//! The perf backend samples every thread through `inherit`. The ctimer backend
//! arms a timer per thread: for threads that register (instrumented Tokio
//! threads, tracked threads) and for every thread its periodic scan of
//! `/proc/self/task` finds. These tests burn CPU on threads that never register,
//! such as the threads of an uninstrumented runtime, and count the CPU samples
//! recorded for each of them.

#![cfg(all(feature = "cpu-profiling", target_os = "linux"))]

mod common;

use common::{CAPTURE_BUFFER_SIZE, capture_processor, decode_all};
use dial9_core::recording::Recorder;
use dial9_core::thread::current_tid;
use dial9_tokio_telemetry::telemetry::analysis_events::{CpuSampleSource, Dial9Event};
use dial9_tokio_telemetry::telemetry::{
    ActiveCpuBackend, CpuProfiler, CpuProfilingConfig, Dial9Handle, Dial9HandleTokioExt,
    MemoryBuffer, RecorderPerfExt, RecorderPipelineExt, TokioAttachOptions, TokioHooks, recorder,
};
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Worker threads in a multi-thread runtime under test.
const WORKERS: usize = 2;
/// Thread CPU time each burn consumes. POSIX CPU timers fire on the kernel
/// tick, so at 999 Hz this is ~20 (HZ=100) to ~200 (HZ=1000) samples a thread.
const BURN: Duration = Duration::from_millis(200);
const FREQUENCY_HZ: u64 = 999;
/// How long ctimer may take to arm or delete a thread's timer: many times its
/// 100 ms scan interval, for a loaded host.
const SCAN_DEADLINE: Duration = Duration::from_secs(10);

/// The ctimer engine (its SIGPROF handler, running flag and per-thread timers)
/// is process-wide, and `cargo test` runs this file's tests as threads of one
/// process. Every test here holds this lock for its whole run.
static CTIMER_LOCK: Mutex<()> = Mutex::new(());

fn ctimer_lock() -> MutexGuard<'static, ()> {
    // A failed test poisons the lock. Its recorder dropped while unwinding,
    // which stopped its profiler, so the next test starts clean.
    CTIMER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug)]
enum Flavor {
    MultiThread,
    CurrentThread,
    Local,
}

fn thread_cpu_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Spin until the calling thread has used `cpu` of CPU time. Returns its tid.
/// With `wait_for_timer`, first spin until the thread has a CPU timer, so a
/// thread that ctimer finds by scanning burns all of `cpu` sampled.
fn burn(cpu: Duration, wait_for_timer: bool) -> u32 {
    let tid = current_tid();
    if wait_for_timer {
        wait_until(&format!("thread {tid} to get a CPU timer"), || {
            tids_with_cpu_timer().is_none_or(|tids| tids.contains(&tid))
        });
    }
    let start = thread_cpu_time();
    let mut x = 0u64;
    while thread_cpu_time() - start < cpu {
        x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
    }
    tid
}

/// Spin until `done` holds, or panic after [`SCAN_DEADLINE`].
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + SCAN_DEADLINE;
    while !done() {
        assert!(
            Instant::now() < deadline,
            "waited {SCAN_DEADLINE:?} for {what}"
        );
        std::thread::yield_now();
    }
}

/// The thread each per-thread CPU timer (ctimer's) signals, one entry per
/// timer, from `/proc/self/timers`, whose entries read
/// `notify: signal/tid.<tid>`. `None` when the kernel does not expose the file.
///
/// The kernel walks the timers afresh on each `read`, a page at a time, and
/// adds a new timer at the head of the list, so a timer created or deleted
/// between two `read`s of one listing makes the second repeat or skip an
/// entry. Hence the listing is read until two in a row agree.
fn cpu_timer_tids() -> Option<Vec<u32>> {
    let read = || std::fs::read_to_string("/proc/self/timers").ok();
    let mut listing = read()?;
    for attempt in 0.. {
        let again = read()?;
        if again == listing {
            break;
        }
        assert!(attempt < 1000, "/proc/self/timers keeps changing");
        listing = again;
    }
    Some(
        listing
            .lines()
            .filter_map(|line| line.strip_prefix("notify:")?.trim().split_once("/tid."))
            .map(|(_, tid)| tid.parse().expect("tid in /proc/self/timers"))
            .collect(),
    )
}

/// Tids of the threads with a CPU timer. `None` when the kernel does not
/// expose `/proc/self/timers`.
fn tids_with_cpu_timer() -> Option<BTreeSet<u32>> {
    Some(cpu_timer_tids()?.into_iter().collect())
}

/// How many CPU timers each thread has. `None` when the kernel does not expose
/// `/proc/self/timers`.
fn cpu_timers_by_tid() -> Option<BTreeMap<u32, usize>> {
    let mut by_tid = BTreeMap::new();
    for tid in cpu_timer_tids()? {
        *by_tid.entry(tid).or_default() += 1;
    }
    Some(by_tid)
}

/// Wait until none of `tids`, threads that exited, has a CPU timer: ctimer's
/// scan deletes them.
fn wait_for_timers_deleted(what: &str, tids: impl IntoIterator<Item = u32>) {
    let tids: BTreeSet<u32> = tids.into_iter().collect();
    if tids_with_cpu_timer().is_none() {
        eprintln!("skipping the deleted-timer check: no /proc/self/timers");
        return;
    }
    wait_until(
        &format!("{what}: exited threads {tids:?} to lose their CPU timers"),
        || tids_with_cpu_timer().is_some_and(|armed| armed.is_disjoint(&tids)),
    );
}

/// Threads that ran on the runtime under test.
struct Run {
    /// The thread that attached and drove the runtime.
    driver_tid: u32,
    /// Where the spawned tasks burned: workers, or the driver for a
    /// `current_thread` runtime.
    task_tids: Vec<u32>,
    blocking_tid: u32,
}

impl Run {
    fn runtime_tids(&self) -> impl Iterator<Item = u32> + '_ {
        self.task_tids
            .iter()
            .copied()
            .chain([self.blocking_tid, self.driver_tid])
    }
}

/// On a new thread: attach a `flavor` runtime to `handle`, burn CPU in spawned
/// tasks and on the blocking pool, drop the runtime and exit the thread.
fn run_uninstrumented(
    handle: &Dial9Handle,
    flavor: Flavor,
    options: TokioAttachOptions,
    configure: impl FnOnce(&mut tokio::runtime::Builder) + Send + 'static,
    wait_for_timer: bool,
) -> Run {
    async fn burn_tasks(wait_for_timer: bool) -> (Vec<u32>, u32) {
        let tasks: Vec<_> = (0..WORKERS)
            .map(|_| tokio::spawn(async move { burn(BURN, wait_for_timer) }))
            .collect();
        let blocking = tokio::task::spawn_blocking(move || burn(BURN, wait_for_timer));
        let mut task_tids = Vec::with_capacity(WORKERS);
        for task in tasks {
            task_tids.push(task.await.expect("burn task"));
        }
        (task_tids, blocking.await.expect("blocking burn task"))
    }

    let handle = handle.clone();
    std::thread::spawn(move || {
        let mut builder = match flavor {
            Flavor::MultiThread => {
                let mut builder = tokio::runtime::Builder::new_multi_thread();
                builder.worker_threads(WORKERS);
                builder
            }
            Flavor::CurrentThread | Flavor::Local => tokio::runtime::Builder::new_current_thread(),
        };
        builder.enable_all();
        configure(&mut builder);
        // Each runtime drops at the end of its arm.
        let (task_tids, blocking_tid) = match flavor {
            Flavor::Local => handle
                .attach_tokio_local_runtime(builder, options)
                .expect("build local runtime")
                .block_on(burn_tasks(wait_for_timer)),
            Flavor::MultiThread | Flavor::CurrentThread => handle
                .attach_tokio_runtime(builder, options)
                .expect("build runtime")
                .block_on(burn_tasks(wait_for_timer)),
        };
        Run {
            driver_tid: current_tid(),
            task_tids,
            blocking_tid,
        }
    })
    .join()
    .expect("driver thread")
}

/// CPU-profile sample counts by tid. Only tids with samples have an entry.
fn cpu_samples_by_tid(events: &[Dial9Event]) -> BTreeMap<u32, usize> {
    let mut by_tid = BTreeMap::new();
    for event in events {
        if let Dial9Event::CpuSampleEvent(s) = event
            && s.source == CpuSampleSource::CpuProfile
        {
            *by_tid.entry(s.tid).or_default() += 1;
        }
    }
    by_tid
}

/// How often the user's thread hooks ran.
#[derive(Default)]
struct HookCalls {
    starts: AtomicUsize,
    stops: AtomicUsize,
}

fn recording_hooks(calls: &Arc<HookCalls>) -> TokioHooks {
    let mut hooks = TokioHooks::default();
    let on_start = calls.clone();
    hooks.on_thread_start(move || {
        on_start.starts.fetch_add(1, Ordering::SeqCst);
    });
    let on_stop = calls.clone();
    hooks.on_thread_stop(move || {
        on_stop.stops.fetch_add(1, Ordering::SeqCst);
    });
    hooks
}

fn cpu_only_options(hooks: Option<TokioHooks>) -> TokioAttachOptions {
    TokioAttachOptions::builder()
        .tokio_instrumentation_enabled(false)
        .maybe_tokio_hooks(hooks)
        .build()
}

fn active_backend(handle: &Dial9Handle) -> Option<ActiveCpuBackend> {
    handle.with_source(|p: &mut CpuProfiler| p.active_backend().clone())
}

/// A recorder whose CPU profiler runs on ctimer, and its captured batches.
fn ctimer_recorder() -> (Recorder, Arc<Mutex<Vec<Vec<u8>>>>) {
    let (capture, batches) = capture_processor();
    let recorder = recorder(MemoryBuffer::new(CAPTURE_BUFFER_SIZE).unwrap())
        .with_cpu_profiling(CpuProfilingConfig::with_ctimer_backend().frequency_hz(FREQUENCY_HZ))
        .with_custom_pipeline(|p| p.pipe(capture))
        .build();
    let backend = active_backend(recorder.handle());
    assert!(
        matches!(backend, Some(ActiveCpuBackend::Ctimer { .. })),
        "the ctimer CPU profiler did not start: {backend:?}"
    );
    (recorder, batches)
}

/// With Tokio instrumentation off, ctimer still samples every thread of the
/// runtime: workers, the blocking pool, and the driving thread of a
/// `current_thread` runtime. Its scan deletes their timers once they exit.
#[rstest]
fn ctimer_samples_threads_of_uninstrumented_runtime(
    #[values(Flavor::MultiThread, Flavor::CurrentThread, Flavor::Local)] flavor: Flavor,
    #[values(false, true)] user_hooks: bool,
) {
    let _ctimer = ctimer_lock();
    let (recorder, batches) = ctimer_recorder();

    let calls = Arc::new(HookCalls::default());
    let run = run_uninstrumented(
        recorder.handle(),
        flavor,
        cpu_only_options(user_hooks.then(|| recording_hooks(&calls))),
        |_| {},
        true,
    );
    wait_for_timers_deleted(&format!("{flavor:?}"), run.runtime_tids());
    recorder.graceful_shutdown(Duration::from_secs(5));

    let events: Vec<Dial9Event> = decode_all(&batches.lock().unwrap());
    let by_tid = cpu_samples_by_tid(&events);
    for tid in run.task_tids.iter().chain([&run.blocking_tid]) {
        assert!(
            by_tid.contains_key(tid),
            "{flavor:?}: thread {tid} burned {BURN:?} of CPU but has no CPU samples (driver {}); samples by tid: {by_tid:?}",
            run.driver_tid
        );
    }

    if user_hooks {
        let starts = calls.starts.load(Ordering::SeqCst);
        let runtime_threads = match flavor {
            Flavor::MultiThread => WORKERS + 1,
            // Only the blocking thread: the driver gets no thread hooks.
            Flavor::CurrentThread | Flavor::Local => 1,
        };
        assert!(
            starts >= runtime_threads,
            "user on_thread_start ran {starts} times, expected one per runtime thread ({runtime_threads})"
        );
        assert_eq!(calls.stops.load(Ordering::SeqCst), starts);
    }
}

/// ctimer samples a thread outside any runtime that never asks to be tracked.
#[test]
fn ctimer_samples_threads_outside_any_runtime() {
    let _ctimer = ctimer_lock();
    let (recorder, batches) = ctimer_recorder();

    let tid = std::thread::spawn(|| burn(BURN, true))
        .join()
        .expect("burn thread");
    wait_for_timers_deleted("plain thread", [tid]);
    recorder.graceful_shutdown(Duration::from_secs(5));

    let by_tid = cpu_samples_by_tid(&decode_all(&batches.lock().unwrap()));
    assert!(
        by_tid.contains_key(&tid),
        "thread {tid} burned {BURN:?} of CPU but has no CPU samples; samples by tid: {by_tid:?}"
    );
}

/// An instrumented runtime's threads register themselves as they start. The
/// scan that runs after must not give them a second timer, which would double
/// their samples.
#[test]
fn ctimer_gives_registered_threads_no_second_timer() {
    let _ctimer = ctimer_lock();
    let (recorder, batches) = ctimer_recorder();
    let Some(before) = cpu_timers_by_tid() else {
        eprintln!("skipping: no /proc/self/timers");
        recorder.graceful_shutdown(Duration::ZERO);
        return;
    };
    assert!(
        before.values().all(|n| *n == 1),
        "threads with several CPU timers at start: {before:?}"
    );

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(WORKERS).enable_all();
    let runtime = recorder
        .handle()
        .attach_tokio_runtime(builder, TokioAttachOptions::default())
        .expect("build runtime");
    let (tids, timers) = runtime.block_on(async {
        let tasks: Vec<_> = (0..WORKERS)
            .map(|_| tokio::spawn(async { burn(BURN, true) }))
            .collect();
        let mut tids = vec![
            tokio::task::spawn_blocking(|| burn(BURN, true))
                .await
                .unwrap(),
        ];
        for task in tasks {
            tids.push(task.await.expect("burn task"));
        }
        // A thread that starts now gets its timer from a scan that ran after
        // every runtime thread registered.
        let probe = std::thread::spawn(|| burn(Duration::ZERO, true));
        probe.join().expect("probe thread");
        (tids, cpu_timers_by_tid().expect("/proc/self/timers"))
    });
    drop(runtime);
    recorder.graceful_shutdown(Duration::from_secs(5));

    for tid in &tids {
        assert_eq!(
            timers.get(tid),
            Some(&1),
            "runtime thread {tid} should have one CPU timer; timers by tid: {timers:?}"
        );
    }
    let by_tid = cpu_samples_by_tid(&decode_all(&batches.lock().unwrap()));
    for tid in &tids {
        assert!(
            by_tid.contains_key(tid),
            "no CPU samples for {tid}: {by_tid:?}"
        );
    }
}

/// Without a ctimer profiler (perf, or no CPU profiler at all), CPU-only mode
/// installs none of dial9's hooks: callbacks set directly on the builder keep
/// running beside the user's `TokioHooks`, and no thread gets a CPU timer. Perf
/// samples the runtime's threads through `inherit`.
#[rstest]
#[case::perf(Some(CpuProfilingConfig::with_perf_backend().frequency_hz(FREQUENCY_HZ)))]
#[case::no_cpu_profiling(None)]
fn uninstrumented_runtime_without_ctimer_installs_no_dial9_hooks(
    #[case] cpu_profiling: Option<CpuProfilingConfig>,
    #[values(Flavor::MultiThread, Flavor::CurrentThread)] flavor: Flavor,
) {
    let _ctimer = ctimer_lock();
    let (capture, batches) = capture_processor();
    let mut builder = recorder(MemoryBuffer::new(CAPTURE_BUFFER_SIZE).unwrap())
        .with_custom_pipeline(|p| p.pipe(capture));
    let expect_samples = cpu_profiling.is_some();
    if let Some(config) = cpu_profiling {
        builder = builder.with_cpu_profiling(config);
    }
    let recorder = builder.build();
    if expect_samples
        && !matches!(
            active_backend(recorder.handle()),
            Some(ActiveCpuBackend::Perf { .. })
        )
    {
        eprintln!("skipping: the perf CPU profiler did not start (likely no perf access)");
        return;
    }
    assert!(!dial9_perf_self_profile::is_ctimer_active());
    let timers_before = tids_with_cpu_timer();

    let builder_starts = Arc::new(AtomicUsize::new(0));
    let on_start = builder_starts.clone();
    let timers_during = Arc::new(Mutex::new(Vec::new()));
    let seen = timers_during.clone();
    let user_stops = Arc::new(AtomicUsize::new(0));
    let on_stop = user_stops.clone();
    let mut hooks = TokioHooks::default();
    hooks.on_thread_stop(move || {
        on_stop.fetch_add(1, Ordering::SeqCst);
    });
    let run = run_uninstrumented(
        recorder.handle(),
        flavor,
        cpu_only_options(Some(hooks)),
        move |b| {
            b.on_thread_start(move || {
                on_start.fetch_add(1, Ordering::SeqCst);
                let tid = current_tid();
                seen.lock()
                    .unwrap()
                    .push((tid, tids_with_cpu_timer().map(|t| t.contains(&tid))));
            });
        },
        false,
    );
    let starts = builder_starts.load(Ordering::SeqCst);
    assert!(
        starts >= 1,
        "on_thread_start set on the builder did not run"
    );
    assert_eq!(
        user_stops.load(Ordering::SeqCst),
        starts,
        "the user's on_thread_stop should run once per started thread"
    );
    if timers_before.is_some() {
        let seen = timers_during.lock().unwrap();
        assert!(
            seen.iter().all(|(_, timer)| *timer == Some(false)),
            "a runtime thread got a CPU timer without a ctimer profiler: {seen:?}"
        );
    }
    assert!(!dial9_perf_self_profile::is_ctimer_active());
    recorder.graceful_shutdown(Duration::from_secs(5));

    let events: Vec<Dial9Event> = decode_all(&batches.lock().unwrap());
    let by_tid = cpu_samples_by_tid(&events);
    if expect_samples {
        for tid in run.task_tids.iter().chain([&run.blocking_tid]) {
            assert!(
                by_tid.contains_key(tid),
                "{flavor:?}: thread {tid} burned {BURN:?} of CPU but has no perf samples; samples by tid: {by_tid:?}"
            );
        }
    } else {
        assert!(
            by_tid.is_empty(),
            "no CPU profiler is configured, yet CPU samples were recorded: {by_tid:?}"
        );
    }
}
