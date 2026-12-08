//! `Dial9Handle::disable` stops the profilers' own sampling, not only the
//! flush thread's drain of it, through a real recorder and flush thread.
//!
//! Its own test binary: ctimer is process-wide state, and perf samples the
//! whole process, so other tests' threads would land samples here.
#![cfg(all(target_os = "linux", feature = "cpu-profiling"))]

use dial9_core::buffer::MemoryBuffer;
use dial9_core::handle::Dial9Handle;
use dial9_core::recorder::recorder;
use dial9_core::shared_state::SharedState;
use dial9_perf_self_profile::{
    ActiveCpuBackend, CpuProfiler, CpuProfilingConfig, RecorderPerfExt, SchedEventConfig,
    SchedProfiler,
};
use rstest::rstest;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Serializes the tests: ctimer's timers and signal handler are process-wide.
static SERIAL: Mutex<()> = Mutex::new(());

const TIMEOUT: Duration = Duration::from_secs(5);

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::yield_now();
    }
}

fn burn_cpu(dur: Duration) {
    let start = Instant::now();
    let mut x = 0u64;
    while start.elapsed() < dur {
        x = std::hint::black_box(x.wrapping_add(1));
    }
}

/// Block on a just-spawned thread, which switches this tracked thread out.
fn force_context_switches() {
    for _ in 0..20 {
        std::thread::spawn(|| {}).join().expect("empty thread");
    }
}

/// Records, pauses, then resumes, checking `drained` (a profiler's
/// samples-drained counter) at each step while `work` gives it something to
/// sample.
fn assert_pause_stops_sampling(
    handle: &Dial9Handle,
    shared: &SharedState,
    drained: impl Fn() -> u64,
    work: impl Fn(),
) {
    wait_for("samples while recording", || {
        work();
        drained() > 0
    });

    handle.disable();
    wait_for("the flush thread to pause the sources", || {
        !shared.sources_recording()
    });
    // The flush thread leaves the sources alone while paused, so drain by
    // hand: first whatever was buffered before the pause took effect.
    shared.flush_sources();
    let at_pause = drained();
    for _ in 0..10 {
        work();
    }
    shared.flush_sources();
    assert_eq!(
        drained(),
        at_pause,
        "the profiler kept sampling after disable(); it must stop the OS sampler, \
         not only the drain"
    );

    handle.enable();
    wait_for("the flush thread to resume the sources", || {
        shared.sources_recording()
    });
    wait_for("samples after enable()", || {
        work();
        drained() > at_pause
    });
}

#[rstest]
#[case::perf(CpuProfilingConfig::default(), true)]
#[case::ctimer(CpuProfilingConfig::with_ctimer_backend(), false)]
fn disable_stops_cpu_sampling_and_enable_resumes_it(
    #[case] config: CpuProfilingConfig,
    #[case] wants_perf: bool,
) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let rec = recorder(MemoryBuffer::new(16 << 20).expect("writer"))
        .with_cpu_profiling(config)
        .build();
    let handle = rec.handle().clone();
    let shared = rec.shared().expect("live recorder").clone();

    let Some(backend) = handle.with_source(|p: &mut CpuProfiler| p.active_backend().clone()) else {
        eprintln!("skipping: the CPU profiler didn't start");
        rec.graceful_shutdown(Duration::ZERO);
        return;
    };
    if wants_perf && matches!(backend, ActiveCpuBackend::Ctimer { .. }) {
        eprintln!("skipping: perf is blocked, the ctimer case covers the fallback");
        rec.graceful_shutdown(Duration::ZERO);
        return;
    }

    // ctimer samples only tracked threads; perf samples the whole process.
    let tracking = handle.track_current_thread().expect("track this thread");
    assert_pause_stops_sampling(
        &handle,
        &shared,
        || {
            handle
                .with_source(|p: &mut CpuProfiler| p.samples_drained())
                .expect("still registered")
        },
        || burn_cpu(Duration::from_millis(30)),
    );
    drop(tracking);
    rec.graceful_shutdown(Duration::ZERO);
}

#[test]
fn disable_stops_sched_sampling_and_enable_resumes_it() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let rec = recorder(MemoryBuffer::new(16 << 20).expect("writer"))
        .with_sched_events(SchedEventConfig::default())
        .build();
    let handle = rec.handle().clone();
    let shared = rec.shared().expect("live recorder").clone();
    let drained = || handle.with_source(|p: &mut SchedProfiler| p.samples_drained());
    if drained().is_none() {
        eprintln!("skipping: the scheduler profiler didn't start (perf blocked?)");
        rec.graceful_shutdown(Duration::ZERO);
        return;
    }

    let tracking = handle.track_current_thread().expect("track this thread");
    assert_pause_stops_sampling(
        &handle,
        &shared,
        || drained().expect("still registered"),
        force_context_switches,
    );
    drop(tracking);
    rec.graceful_shutdown(Duration::ZERO);
}
