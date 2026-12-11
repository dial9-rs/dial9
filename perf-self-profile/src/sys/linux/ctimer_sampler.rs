//! ctimer-based CPU sampler, provides a fallback for CPU profiling
//! when kernel restrictions make perf inaccessible.
//!
//! Uses per-thread CPU timers to deliver SIGPROF,
//! then unwinds frame pointers via safe_load.

use core::{mem, ptr};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use super::fp_profiler::{
    self, ctimer, sample_buffer,
    unwind::{self, MAX_FRAMES},
};
use super::{call_site_addr, gettid};

use super::sampler::SamplerBackend;

use crate::sampler::{Sample, SamplerConfig};

static CTIMER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Whether the `SIGPROF` walk repairs frameless leaves. Its own flag rather than
/// "the table exists": another sampler that asked for recovery may have built
/// the table, and that must not turn it on here.
static RECOVER_LEAF_CALLERS: AtomicBool = AtomicBool::new(false);

pub fn is_ctimer_active() -> bool {
    CTIMER_ACTIVE.load(Ordering::Relaxed)
}

#[derive(Debug)]
pub(crate) struct CtimerSampler {
    /// Set for a process-wide sampler.
    #[cfg(target_os = "linux")]
    scanner: Option<scanner::ThreadScanner>,
}

impl CtimerSampler {
    /// Install signal handlers and start the ctimer engine. Does NOT register
    /// any threads. Callers must invoke `track_current_thread` per thread to
    /// begin receiving samples.
    pub fn start(config: &SamplerConfig) -> io::Result<Self> {
        use crate::SamplingMode;

        let freq = match config.sampling {
            SamplingMode::FrequencyHz(hz) => hz.max(1),
            SamplingMode::Period(p) => {
                // Period-based sampling counts kernel events (context switches,
                // tracepoints) which have no userspace equivalent. ctimer can
                // only do frequency-based CPU-time sampling.
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "ctimer fallback does not support period-based sampling \
                         (SamplingMode::Period({p})): event-based sources like \
                         context switches require perf to be accessible"
                    ),
                ));
            }
        };
        let interval_ns = 1_000_000_000i64 / (freq as i64);

        unsafe {
            fp_profiler::install_handler().map_err(|e| {
                io::Error::other(format!("failed to install safe_load SIGSEGV handler: {e}"))
            })?;
        }

        // The SIGPROF walk reads the function-start table from signal context,
        // where it cannot be built, so build it before the first sample. Only
        // the aarch64 walk reads it; elsewhere `unwind_with_lr` ignores `lr`.
        let recover = cfg!(target_arch = "aarch64") && config.recover_leaf_callers;
        if recover {
            crate::sys::func_starts::init();
        }
        RECOVER_LEAF_CALLERS.store(recover, Ordering::Release);

        unsafe {
            ctimer::start(interval_ns, sigprof_handler)
                .map_err(|e| io::Error::other(format!("failed to start ctimer: {e}")))?;
        }

        CTIMER_ACTIVE.store(true, Ordering::Release);

        Ok(Self {
            #[cfg(target_os = "linux")]
            scanner: None,
        })
    }

    /// Like [`start`](Self::start), but sample every thread of the process:
    /// arm a timer for each thread now, then every
    /// [`THREAD_SCAN_INTERVAL`](scanner::THREAD_SCAN_INTERVAL) for each thread
    /// that started, and delete those of threads that exited. If the thread
    /// that does this cannot start, only registered threads are sampled.
    #[cfg(target_os = "linux")]
    pub fn start_process_wide(config: &SamplerConfig) -> io::Result<Self> {
        let mut sampler = Self::start(config)?;
        match scanner::ThreadScanner::start() {
            Ok(scanner) => sampler.scanner = Some(scanner),
            Err(e) => tracing::warn!(
                "ctimer: cannot start the thread that finds the threads to sample, \
                 so only registered threads are sampled: {e}"
            ),
        }
        Ok(sampler)
    }
}

impl SamplerBackend for CtimerSampler {
    fn active_backend(&self) -> crate::sampler::ActiveCpuBackend {
        crate::sampler::ActiveCpuBackend::Ctimer
    }

    fn track_current_thread(&mut self) -> io::Result<()> {
        ctimer::register_thread()
            .map_err(|e| io::Error::other(format!("ctimer::register_thread failed: {e}")))
    }

    fn stop_tracking_current_thread(&mut self) {
        ctimer::unregister_thread();
    }

    fn has_pending(&self) -> bool {
        sample_buffer::has_pending()
    }

    fn for_each_sample(&mut self, f: &mut dyn FnMut(&Sample)) {
        let mut sample = Sample {
            ip: 0,
            pid: 0,
            tid: 0,
            time: 0,
            cpu: None,
            period: 0,
            callchain: Vec::with_capacity(MAX_FRAMES),
            raw: None,
        };

        sample_buffer::drain(|raw| {
            let n = (raw.num_frames as usize).min(MAX_FRAMES);
            sample.callchain.clear();
            sample.callchain.extend_from_slice(&raw.frames[..n]);
            // Frame 0 is the interrupted PC; the rest are return addresses.
            for ret in sample.callchain.iter_mut().skip(1) {
                *ret = call_site_addr(*ret);
            }
            sample.ip = sample.callchain.first().copied().unwrap_or(0);
            sample.pid = raw.pid;
            sample.tid = raw.tid;
            sample.time = raw.time;
            sample.cpu = raw.cpu;
            sample.period = raw.period;
            f(&sample);
        });
    }

    fn drain_samples(&mut self) -> Vec<Sample> {
        let mut samples = Vec::new();
        self.for_each_sample(&mut |s| samples.push(s.clone()));
        samples
    }

    fn take_lost(&mut self) -> u64 {
        sample_buffer::take_dropped_count() as u64
    }

    fn disable(&self) {
        ctimer::disable();
    }

    fn enable(&self) {
        ctimer::enable();
    }
}

impl Drop for CtimerSampler {
    fn drop(&mut self) {
        // Stopped first, so no scan arms a timer after `stop`.
        #[cfg(target_os = "linux")]
        drop(self.scanner.take());
        ctimer::stop();
        CTIMER_ACTIVE.store(false, Ordering::Release);
    }
}

/// Process-wide sampling: the thread that finds the threads to sample.
#[cfg(target_os = "linux")]
mod scanner {
    use std::io;
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::thread;
    use std::time::Duration;

    use dial9_core::rate_limited;

    use super::ctimer;

    /// How often a process-wide sampler looks for threads that started or
    /// exited. A thread that starts is sampled from the next scan, unless it
    /// registers itself first.
    pub(super) const THREAD_SCAN_INTERVAL: Duration = Duration::from_millis(100);

    /// The scanner waits at least this many times the CPU time its last scan
    /// spent listing the threads, so listing uses at most 0.1% of a core, up
    /// to [`MAX_SCAN_INTERVAL`]. CPU time, not elapsed time, so a scan that
    /// was descheduled or throttled does not delay the next. Arming a new
    /// thread's timer is left out: it is paid once per thread, not per scan.
    /// On a Graviton3, listing costs 0.3 µs of CPU per thread back to back
    /// (`benches/ctimer_scan.rs`) and 0.8 µs with the caches cold between
    /// scans, so the interval lengthens past about 150 threads and reaches
    /// the maximum past about 1000.
    const SCAN_COST_FACTOR: u32 = 1000;

    /// The longest wait between scans, however many threads there are: a new
    /// thread waits at most this long for its first sample.
    pub(super) const MAX_SCAN_INTERVAL: Duration = Duration::from_secs(1);

    /// The wait before the next scan, after one that spent `listed_in` of CPU
    /// time listing the threads.
    fn next_scan_in(interval: Duration, listed_in: Duration) -> Duration {
        interval
            .max(listed_in.saturating_mul(SCAN_COST_FACTOR))
            .min(MAX_SCAN_INTERVAL)
    }

    /// Run one [`ctimer::scan_threads`], logging a failure to list the
    /// threads. Returns the CPU time it spent listing them.
    fn scan_threads(tids: &mut Vec<libc::pid_t>) -> Duration {
        match ctimer::scan_threads(tids) {
            Ok(scan) => scan.listed_in,
            Err(e) => {
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!(
                        "ctimer: cannot list this process's threads to sample them: {e}"
                    );
                });
                Duration::ZERO
            }
        }
    }

    /// The thread that runs [`scan_threads`] every interval, until dropped.
    #[derive(Debug)]
    pub(super) struct ThreadScanner {
        /// Set to `true` to stop the thread.
        stop: Arc<(Mutex<bool>, Condvar)>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl ThreadScanner {
        /// Start the thread that scans every interval, then scan on the
        /// calling thread, so every thread alive now has a timer on return.
        /// Scans nothing if the thread cannot start.
        pub(super) fn start() -> io::Result<Self> {
            let stop = Arc::new((Mutex::new(false), Condvar::new()));
            let thread = thread::Builder::new().name("dial9-ctimer".into()).spawn({
                let stop = stop.clone();
                move || {
                    let (stopped, wake) = &*stop;
                    let mut tids = Vec::new();
                    let mut listed_in = Duration::ZERO;
                    loop {
                        let guard = stopped.lock().unwrap_or_else(PoisonError::into_inner);
                        let wait = next_scan_in(THREAD_SCAN_INTERVAL, listed_in);
                        let (guard, _) = wake
                            .wait_timeout_while(guard, wait, |stopped| !*stopped)
                            .unwrap_or_else(PoisonError::into_inner);
                        if *guard {
                            return;
                        }
                        drop(guard);
                        listed_in = scan_threads(&mut tids);
                    }
                }
            })?;
            scan_threads(&mut Vec::new());
            Ok(Self {
                stop,
                thread: Some(thread),
            })
        }
    }

    impl Drop for ThreadScanner {
        fn drop(&mut self) {
            let (stopped, wake) = &*self.stop;
            *stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
            wake.notify_all();
            if let Some(thread) = self.thread.take()
                && thread.join().is_err()
            {
                tracing::warn!("ctimer: the thread scanner panicked");
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The scanner keeps its interval unless listing the threads costs
        /// more than 0.1% of it, then waits 1000 times the listing, up to
        /// `MAX_SCAN_INTERVAL`.
        #[rstest::rstest]
        #[case::cheap(Duration::from_micros(70), Duration::from_millis(100))]
        #[case::at_budget(Duration::from_micros(100), Duration::from_millis(100))]
        #[case::costly(Duration::from_micros(500), Duration::from_millis(500))]
        #[case::capped(Duration::from_millis(5), MAX_SCAN_INTERVAL)]
        #[case::stalled(Duration::from_secs(60), MAX_SCAN_INTERVAL)]
        fn scans_use_at_most_a_thousandth_of_a_core(
            #[case] took: Duration,
            #[case] want: Duration,
        ) {
            assert_eq!(next_scan_in(THREAD_SCAN_INTERVAL, took), want);
        }
    }
}

// Fired by per-thread CPU timers, must be async-signal-safe.
extern "C" fn sigprof_handler(
    _signo: libc::c_int,
    info: *mut libc::siginfo_t,
    ucontext: *mut libc::c_void,
) {
    if !ctimer::is_running() {
        return;
    }

    // SAFETY: all operations are async-signal-safe.
    unsafe {
        let Some(mut slot) = sample_buffer::claim_slot() else {
            return; // buffer full, sample dropped (counted internally)
        };

        let pid = libc::getpid() as u32;
        let tid = gettid() as u32;

        let mut cpu_raw = 0u32;
        // SAFETY: `getcpu` writes one `u32` through `&mut cpu_raw`, node/cache pointers are null (allowed).
        let cpu = if libc::syscall(
            libc::SYS_getcpu,
            &mut cpu_raw,
            ptr::null_mut::<libc::c_void>(),
            ptr::null_mut::<libc::c_void>(),
        ) == 0
        {
            Some(cpu_raw)
        } else {
            None
        };

        let mut ts: libc::timespec = mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        let time = ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64;

        // Account for the number of missed timer expirations.
        let interval_ns = ctimer::interval_ns() as u64;
        let overruns = ctimer::signal_overrun(info);
        let period = interval_ns.saturating_mul(1 + overruns);

        slot.write(pid, tid, time, cpu, period);

        // Unwind into the slot's frame buffer.
        //
        // On Android, the safe_load SIGSEGV recovery used by the
        // frame-pointer unwinder only works if safe_load faults can be
        // recovered. Android apps register through `libsigchain` (ART's
        // signal-chaining library); standalone native processes install the
        // handler directly. Otherwise a bad FP read could crash the process,
        // so we degrade to a single-PC sample.
        //
        // We also can't use `libc::ucontext_t` on Android because the
        // libc crate's struct is missing the 120-byte `__padding` between
        // `uc_sigmask` and `uc_mcontext` (Bionic pads sigmask to 128 bytes,
        // but the libc crate's sigset_t is only 8 bytes). Read the PC
        // directly at the correct offset for the fallback path.
        #[cfg(target_os = "android")]
        {
            if crate::sys::fp_profiler::fp_unwind_supported() {
                let result = unwind::unwind_from_ucontext(
                    ucontext,
                    slot.frames_mut(),
                    RECOVER_LEAF_CALLERS.load(Ordering::Acquire),
                );
                slot.set_num_frames(result.frames_written as u32);
            } else {
                let pc = crate::sys::fp_profiler::bionic_arm64::android_ucontext_pc(ucontext);
                let frames = slot.frames_mut();
                if !frames.is_empty() {
                    frames[0] = pc;
                }
                slot.set_num_frames(1);
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            let result = unwind::unwind_from_ucontext(
                ucontext,
                slot.frames_mut(),
                RECOVER_LEAF_CALLERS.load(Ordering::Acquire),
            );
            slot.set_num_frames(result.frames_written as u32);
        }

        slot.commit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SamplingMode;

    #[test]
    fn start_rejects_period_mode() {
        let config = SamplerConfig {
            sampling: SamplingMode::Period(1),
            ..Default::default()
        };
        let err = CtimerSampler::start(&config).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(target_os = "linux")]
    /// A process-wide sampler has armed the threads already running when it
    /// returns, without waiting for its first periodic scan.
    #[test]
    fn process_wide_start_arms_running_threads_at_once() {
        let _g = ctimer::test_lock();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel::<()>();
        let running = std::thread::spawn(move || {
            tid_tx.send(gettid()).unwrap();
            // Returns Err once the sender drops: the signal to exit.
            while exit_rx.recv().is_ok() {}
        });
        let tid = tid_rx.recv().unwrap();

        let sampler = CtimerSampler::start_process_wide(&SamplerConfig::default()).expect("start");
        let armed = ctimer::armed_tids();
        drop(sampler);
        drop(exit_tx);
        running.join().unwrap();
        assert!(
            armed.contains(&tid),
            "thread {tid} had no timer when start_process_wide returned: {armed:?}"
        );
    }
}
