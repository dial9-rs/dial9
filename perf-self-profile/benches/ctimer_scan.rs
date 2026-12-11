//! Benchmark for the ctimer thread scan, which a process-wide ctimer sampler
//! runs every 100 ms to arm timers for new threads and delete those of exited
//! ones.
//!
//! Measures one scan of a process with N idle threads when nothing changed
//! (the steady state), and one scan that finds 16 new threads.
//! Run with: cargo bench --bench ctimer_scan --features __internal-bench
//!
//! Requires Linux.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    use criterion::Criterion;
    let mut criterion = Criterion::default().configure_from_args();
    bench::steady_state(&mut criterion);
    bench::arrivals(&mut criterion);
    criterion.final_summary();
}

#[cfg(target_os = "linux")]
mod bench {
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use criterion::{BenchmarkId, Criterion};
    use dial9_perf_self_profile::__bench_internals::{scan_threads, start_ctimer, stop_ctimer};

    /// The scanner's sampling interval: 999 Hz, the CPU profiler's default.
    const INTERVAL_NS: i64 = 1_000_000_000 / 999;

    extern "C" fn ignore(_: libc::c_int, _: *mut libc::siginfo_t, _: *mut libc::c_void) {}

    /// Threads that wait, using no CPU, until dropped.
    struct Idle {
        exit: Option<mpsc::Sender<()>>,
        threads: Vec<JoinHandle<()>>,
    }

    impl Idle {
        fn spawn(n: usize) -> Self {
            let (exit, exit_rx) = mpsc::channel::<()>();
            let exit_rx = std::sync::Arc::new(std::sync::Mutex::new(exit_rx));
            let threads = (0..n)
                .map(|_| {
                    let exit_rx = exit_rx.clone();
                    std::thread::Builder::new()
                        .stack_size(64 << 10)
                        .spawn(move || {
                            // Returns Err once the sender drops.
                            while exit_rx.lock().unwrap().recv().is_ok() {}
                        })
                        .expect("spawn idle thread")
                })
                .collect();
            Idle {
                exit: Some(exit),
                threads,
            }
        }
    }

    impl Drop for Idle {
        fn drop(&mut self) {
            drop(self.exit.take());
            for thread in self.threads.drain(..) {
                thread.join().unwrap();
            }
        }
    }

    fn with_session(f: impl FnOnce()) {
        // SAFETY: `ignore` is async-signal-safe.
        unsafe { start_ctimer(INTERVAL_NS, ignore) }.expect("start ctimer");
        f();
        stop_ctimer();
    }

    /// A scan of a process whose threads all have timers already.
    pub fn steady_state(c: &mut Criterion) {
        let mut group = c.benchmark_group("ctimer_scan/steady_state");
        for n in [16usize, 128, 1024] {
            with_session(|| {
                let _idle = Idle::spawn(n);
                let mut tids = Vec::new();
                scan_threads(&mut tids).expect("scan");
                group.bench_function(BenchmarkId::from_parameter(n), |b| {
                    b.iter(|| scan_threads(&mut tids).expect("scan"))
                });
            });
        }
        group.finish();
    }

    /// A scan that arms timers for 16 threads that started since the last,
    /// in a process with 128 other threads.
    pub fn arrivals(c: &mut Criterion) {
        with_session(|| {
            let _idle = Idle::spawn(128);
            let mut tids = Vec::new();
            scan_threads(&mut tids).expect("scan");
            c.bench_function("ctimer_scan/16_new_threads", |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        let new = Idle::spawn(16);
                        let start = Instant::now();
                        let scan = scan_threads(&mut tids).expect("scan");
                        total += start.elapsed();
                        assert_eq!(scan.added, 16, "{scan:?}");
                        drop(new);
                        scan_threads(&mut tids).expect("scan");
                    }
                    total
                })
            });
        });
    }
}
