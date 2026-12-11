//! Verify that CPU profile sample timestamps align with wall-clock timestamps,
//! and that samples are attributed to the correct worker thread.
//!
//! We spawn async tasks that sleep (150ms), burn CPU (80ms), then sleep again.
//! The burning thread's CPU samples must land within its burn windows. If the
//! perf clock were CLOCK_MONOTONIC_RAW instead of CLOCK_MONOTONIC, timestamps
//! would be offset by ~25ms and many samples would spill outside the expected
//! windows.
//!
//! The profiler also samples other threads, such as the recorder's flush
//! thread, whose CPU time has nothing to do with the windows. Only samples
//! from the thread that burned are checked against them.
//!
//! Worker attribution: because each task is awaited sequentially and the CPU
//! burn blocks the worker thread, all of the burning thread's samples within a
//! burn window must be attributed to the single worker that was running that
//! task.  We discover that worker by finding the `PollStart` event whose time
//! interval (PollStart → corresponding PollEnd) contains the burn window.

#![cfg(all(feature = "cpu-profiling", target_os = "linux"))]
// This test intentionally inspects the deprecated `CpuSampleEvent::worker_id`
// to assert the producer still writes the `UNKNOWN` sentinel for unattributed
// samples (consumers must infer attribution from tid + park/unpark instead).
#![allow(deprecated)]

mod common;

use common::{CAPTURE_BUFFER_SIZE, capture_processor, decode_all};
use dial9_tokio_telemetry::telemetry::MemoryBuffer;
use dial9_tokio_telemetry::telemetry::analysis_events::{CpuSampleSource, Dial9Event, WorkerId};

#[test]
fn cpu_sample_timestamps_align_with_wall_clock() {
    let _ = tracing_subscriber::fmt::try_init();
    use dial9_tokio_telemetry::telemetry::CpuProfilingConfig;
    use dial9_tokio_telemetry::telemetry::clock_monotonic_ns;
    use dial9_tokio_telemetry::telemetry::{
        RecorderPerfExt, RecorderPipelineExt, TokioAttachOptions, recorder,
    };
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let (capture, batches) = capture_processor();

    let num_workers = 2u64;

    let recorder = recorder(MemoryBuffer::new(CAPTURE_BUFFER_SIZE).unwrap())
        .with_cpu_profiling(CpuProfilingConfig::default().frequency_hz(999))
        .with_custom_pipeline(|p| p.pipe(capture))
        .build();
    let rt = common::attach(
        &recorder,
        num_workers as usize,
        TokioAttachOptions::default(),
    );

    // All timestamps are now absolute CLOCK_MONOTONIC nanoseconds.
    let _trace_start = recorder.start_time();
    let burn_windows: Arc<Mutex<Vec<BurnWindow>>> = Arc::new(Mutex::new(Vec::new()));

    // Pattern: 150ms sleep → 80ms burn → 150ms sleep, repeated sequentially.
    // The 150ms gaps are much larger than the ~25ms MONOTONIC_RAW offset,
    // so a clock mismatch will cause samples to spill outside burn windows.
    rt.block_on(async {
        for _ in 0..3u64 {
            let windows = burn_windows.clone();
            dial9_tokio_telemetry::telemetry::spawn(async move {
                std::thread::sleep(Duration::from_millis(150));
                let tid = nix::unistd::gettid().as_raw() as u32;
                let start_ns = clock_monotonic_ns();
                burn_cpu(Duration::from_millis(80));
                let end_ns = clock_monotonic_ns();
                std::thread::sleep(Duration::from_millis(150));
                windows.lock().unwrap().push(BurnWindow {
                    start_ns,
                    end_ns,
                    tid,
                });
            })
            .await
            .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    });

    drop(rt);
    recorder.graceful_shutdown(Duration::from_secs(1));

    let b = batches.lock().unwrap();
    let events: Vec<Dial9Event> = decode_all(&b);
    let windows = burn_windows.lock().unwrap();

    // ── Extract CPU samples ────────────────────────────────────────────────
    // (timestamp_ns, tid, worker_id)
    let cpu_samples: Vec<(u64, u32, WorkerId)> = events
        .iter()
        .filter_map(|e| match e {
            Dial9Event::CpuSampleEvent(s) if s.source == CpuSampleSource::CpuProfile => {
                Some((s.timestamp_ns, s.tid, s.worker_id))
            }
            _ => None,
        })
        .collect();

    let cpu_ts: Vec<u64> = cpu_samples.iter().map(|&(t, _, _)| t).collect();
    assert!(!cpu_ts.is_empty(), "expected CPU profile samples");

    // ── Build poll intervals: (poll_start_ns, poll_end_ns, worker_id) ─────
    //
    // We track open PollStart events per worker and close them when we see a
    // matching PollEnd.  Each closed interval is recorded so we can later
    // identify which worker was running during each burn window.
    let mut poll_intervals: Vec<(u64, u64, WorkerId)> = Vec::new();
    {
        // worker_id → poll_start_ns
        let mut open: std::collections::HashMap<WorkerId, u64> = std::collections::HashMap::new();
        for event in &events {
            match event {
                Dial9Event::PollStartEvent(e) => {
                    open.insert(e.worker_id, e.timestamp_ns);
                }
                Dial9Event::PollEndEvent(e) => {
                    if let Some(start) = open.remove(&e.worker_id) {
                        poll_intervals.push((start, e.timestamp_ns, e.worker_id));
                    }
                }
                _ => {}
            }
        }
    }

    // ── For each burn window, find the worker that owned it ───────────────
    //
    // The burn window must be fully contained within a single poll interval
    // because `std::thread::sleep` blocks the worker and tokio does not
    // preempt it to another task.  We use a small slack to account for the
    // fact that PollStart/PollEnd timestamps are recorded just outside the
    // actual burn.
    let slack_ns = 1_000_000u64; // 1 ms

    for (i, window) in windows.iter().enumerate() {
        let (burn_start, burn_end, burn_tid) = (window.start_ns, window.end_ns, window.tid);
        // ── Timestamp alignment: at least one of the burning thread's samples
        // must fall in the window ──
        let in_window: Vec<(u64, WorkerId)> = cpu_samples
            .iter()
            .filter(|&&(t, tid, _)| window.contains(t, tid, slack_ns))
            .map(|&(t, _, worker)| (t, worker))
            .collect();

        let distance = |t: u64| {
            if t < burn_start {
                burn_start - t
            } else {
                t.saturating_sub(burn_end)
            }
        };
        // This thread's sample timestamps, nearest the window first.
        let mut burn_ts: Vec<u64> = cpu_samples
            .iter()
            .filter(|&&(_, tid, _)| tid == burn_tid)
            .map(|&(t, _, _)| t)
            .collect();
        burn_ts.sort_by_key(|&t| distance(t));
        let closest = burn_ts.first().map_or(u64::MAX, |&t| distance(t));

        eprintln!(
            "burn window {i}: [{burn_start}..{burn_end}] ({}ms) on tid {burn_tid}, {} samples in window, closest: {}us",
            (burn_end - burn_start) / 1_000_000,
            in_window.len(),
            closest / 1_000,
        );

        assert!(
            !in_window.is_empty(),
            "burn window {i} ({}ms) had no CPU samples from tid {burn_tid} within {slack_ns}ns slack.\n\
             closest was {closest}ns away.\n\
             tid {burn_tid} timestamps nearest the window (up to 20): {:?}",
            (burn_end - burn_start) / 1_000_000,
            &burn_ts[..burn_ts.len().min(20)]
        );

        // ── Worker attribution: find the poll interval covering this burn ──
        //
        // We extend both ends of the burn window by `slack_ns` when checking
        // containment so that scheduling jitter at the boundary doesn't cause
        // a false miss.
        let owning_poll = poll_intervals
            .iter()
            .find(|&&(ps, pe, _)| ps <= burn_start + slack_ns && pe + slack_ns >= burn_end);

        if let Some(&(ps, pe, expected_worker)) = owning_poll {
            eprintln!(
                "  burn window {i} owned by worker {expected_worker} \
                 (poll [{ps}..{pe}])"
            );
            // Every sample the burning thread took inside this window must be
            // attributed to `expected_worker`.  Any other worker would mean
            // the profiler mis-attributed the sample.
            // Skip UNKNOWN_WORKER (255) samples — on CI the profiler can fire
            // before the thread-to-worker mapping is visible.
            for &(t, w) in &in_window {
                if w == WorkerId::UNKNOWN {
                    continue;
                }
                assert_eq!(
                    w, expected_worker,
                    "burn window {i}: CPU sample at {t}ns was attributed to worker \
                     {w} but the task was running on worker {expected_worker}.\n\
                     burn window: [{burn_start}..{burn_end}]\n\
                     poll interval: [{ps}..{pe}]"
                );
            }
        } else {
            panic!(
                "burn window {i} [{burn_start}..{burn_end}] \
                 could not be matched to a poll interval; \
                 skipping worker attribution check for this window.\n\
                 available poll intervals: {poll_intervals:?}"
            );
        }
    }

    // ── Global: ≥90 % of the burning threads' samples must fall within
    // their burn windows ───
    // With correct clocks, nearly 100 % will. With a 25 ms offset, many spill.
    // Other threads' samples are left out. `burn_cpu` stops on wall time, so
    // load cuts the burn thread's samples but not other threads', which do
    // fixed work; counting them would let load alone push the ratio under 90%.
    let burn_tids: std::collections::HashSet<u32> = windows.iter().map(|w| w.tid).collect();
    let burn_samples: Vec<(u64, u32)> = cpu_samples
        .iter()
        .filter(|&&(_, tid, _)| burn_tids.contains(&tid))
        .map(|&(t, tid, _)| (t, tid))
        .collect();
    let total = burn_samples.len();
    let in_any_window = burn_samples
        .iter()
        .filter(|&&(t, tid)| windows.iter().any(|w| w.contains(t, tid, slack_ns)))
        .count();
    let other_threads = cpu_samples.len() - total;
    let pct = in_any_window as f64 / total as f64 * 100.0;
    eprintln!(
        "{in_any_window}/{total} burn-thread samples in burn windows ({pct:.1}%); \
         {other_threads} samples from other threads not counted"
    );
    assert!(
        pct >= 90.0,
        "only {pct:.1}% of the burning threads' CPU samples ({in_any_window}/{total}) fell \
         within their burn windows (expected >=90%). \
         likely clock domain mismatch (CLOCK_MONOTONIC_RAW vs CLOCK_MONOTONIC)"
    );

    // ── All samples must lie within the total test duration ───────────────
    let now = clock_monotonic_ns();
    for &t in &cpu_ts {
        assert!(
            t <= now + slack_ns,
            "CPU sample timestamp {t}ns exceeds current time {now}ns"
        );
    }
}

/// Wall-clock span, in `CLOCK_MONOTONIC` nanoseconds, during which thread
/// `tid` burned CPU.
struct BurnWindow {
    start_ns: u64,
    end_ns: u64,
    tid: u32,
}

impl BurnWindow {
    /// Whether a sample taken on `tid` at `t` falls in this window, allowing
    /// `slack_ns` at each edge.
    fn contains(&self, t: u64, tid: u32, slack_ns: u64) -> bool {
        tid == self.tid
            && t >= self.start_ns.saturating_sub(slack_ns)
            && t <= self.end_ns + slack_ns
    }
}

fn burn_cpu(duration: std::time::Duration) {
    let start = std::time::Instant::now();
    let mut x: u64 = 1;
    while start.elapsed() < duration {
        for _ in 0..1000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
        std::hint::black_box(x);
    }
}

/// Verify that `ThreadNameDef` events are emitted for non-worker threads:
/// - A plain `std::thread` spawned outside the runtime
/// - A `spawn_blocking` task running on tokio's blocking pool
///
/// Both threads burn CPU for longer than the source drain interval, then exit.
/// The drain eagerly caches thread names from `/proc/self/task/<tid>/comm`
/// while the threads are still alive. The final `ThreadNameDef` emission
/// happens later at write time, after the threads have exited — proving the
/// eager cache is necessary.
///
/// `BURN` has to outlive a drain, which the flush loop runs every
/// `SELF_DRAIN_INTERVAL` (200) cycles of 5ms, so once a second. A shorter burn
/// races: the thread exits first, `/proc` no longer has its `comm`, and the
/// samples arrive with no name at all.
#[test]
fn thread_name_attribution_for_external_and_blocking_threads() {
    let _ = tracing_subscriber::fmt::try_init();
    use dial9_tokio_telemetry::telemetry::CpuProfilingConfig;
    use dial9_tokio_telemetry::telemetry::{
        Dial9HandleTokioExt, RecorderPerfExt, RecorderPipelineExt, TokioAttachOptions, recorder,
    };
    use std::time::Duration;

    let (capture, batches) = capture_processor();

    let recorder = recorder(MemoryBuffer::new(CAPTURE_BUFFER_SIZE).unwrap())
        .with_cpu_profiling(CpuProfilingConfig::default().frequency_hz(999))
        .with_custom_pipeline(|p| p.pipe(capture))
        .build();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .enable_all()
        .worker_threads(2)
        .thread_name("test-traced-runtime");
    let rt = recorder
        .handle()
        .attach_tokio_runtime(builder, TokioAttachOptions::default())
        .expect("build tokio runtime");

    // Long enough to still be running when a drain lands; see the doc above.
    const BURN: Duration = Duration::from_millis(1500);

    // ── std::thread with a known name — exits before write ───────────────
    let ext_handle = std::thread::Builder::new()
        .name("my-ext-thread".into())
        .spawn(|| burn_cpu(BURN))
        .unwrap();

    // ── spawn_blocking — also exits before write ─────────────────────────
    let blocking_handle = rt.spawn(async {
        tokio::task::spawn_blocking(|| burn_cpu(BURN));
        tokio::task::spawn_blocking(|| {
            let tid = nix::unistd::gettid().as_raw() as u32;
            burn_cpu(BURN);
            tid
        })
        .await
        .unwrap()
    });

    // Wait for both to finish — threads are gone after this point
    ext_handle.join().unwrap();
    let blocking_tid = rt.block_on(async {
        let tid = blocking_handle.await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        tid
    });

    drop(rt);
    recorder.graceful_shutdown(Duration::from_secs(1));

    let b = batches.lock().unwrap();
    let events: Vec<Dial9Event> = decode_all(&b);

    // ── Collect thread names from CpuSample events ─────────────────────
    let thread_defs: Vec<(u32, &str)> = events
        .iter()
        .filter_map(|e| match e {
            Dial9Event::CpuSampleEvent(s) => s.thread_name.as_deref().map(|name| (s.tid, name)),
            _ => None,
        })
        .collect();

    let unique_defs: std::collections::HashMap<u32, &str> = thread_defs.iter().copied().collect();
    eprintln!("Thread names from CpuSample events: {unique_defs:?}");

    // ── Verify the external thread name appears ──────────────────────────
    let ext_def = thread_defs
        .iter()
        .find(|(_, name)| *name == "my-ext-thread");
    // The ctimer fallback only samples dial9-registered threads, so it can
    // never name an external one: report the backend or the failure reads as a
    // missing name rather than a missing profiler.
    let backend = if dial9_perf_self_profile::is_ctimer_active() {
        "ctimer"
    } else {
        "perf"
    };
    assert!(
        ext_def.is_some(),
        "expected CpuSample with thread_name 'my-ext-thread', got: {unique_defs:?} (backend: {backend})"
    );
    let ext_tid = ext_def.unwrap().0;

    // ── Verify the blocking thread has the expected name ────────────────
    let blocking_name = unique_defs.get(&blocking_tid);
    eprintln!("Blocking thread tid={blocking_tid}, name={blocking_name:?}");
    assert!(
        blocking_name.is_some_and(|n| n.starts_with("test-traced-run")),
        "expected blocking thread name starting with 'test-traced-run', got: {blocking_name:?} [{unique_defs:?}]"
    );

    // ── Verify CpuSamples exist for both tids ────────────────────────────
    // Samples carry `WorkerId::UNKNOWN` and are identified by `tid`; external
    // and blocking-pool threads have no worker id to attribute to, so the
    // assertions match on tid alone.
    let ext_samples: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(e, Dial9Event::CpuSampleEvent(s)
            if s.tid == ext_tid && s.worker_id == WorkerId::UNKNOWN)
        })
        .collect();
    assert!(
        !ext_samples.is_empty(),
        "expected CPU samples for external thread tid={ext_tid}"
    );

    let blocking_samples: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(e, Dial9Event::CpuSampleEvent(s)
            if s.tid == blocking_tid && s.worker_id == WorkerId::UNKNOWN)
        })
        .collect();
    assert!(
        !blocking_samples.is_empty(),
        "expected CPU samples for blocking thread tid={blocking_tid}"
    );
}
