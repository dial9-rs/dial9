//! Per-thread CPU timer engine, equivalent to async-profiler's `-e ctimer`.
//!
//! Uses `timer_create(CLOCK_THREAD_CPUTIME_ID, ...)` with `SIGEV_THREAD_ID`
//! so each thread gets its own timer that fires SIGPROF *on that thread*
//! when it has consumed N nanoseconds of CPU time.
//!
//! This avoids two itimer biases:
//!   1. process-wide SIGPROF delivery picks threads without CPU-time weighting,
//!      so hot threads are undersampled.
//!   2. Only one itimer signal can be pending per process at a time, so on
//!      multi-core workloads you systematically lose samples.
//!
//! ctimer avoids both by binding each timer to a specific tid (`SIGEV_THREAD_ID`)
//! and charging against per-thread CPU time.
//!
//! # Lifecycle
//!
//! 1. Call `start(interval_ns)` once in the main thread to install the SIGPROF handler.
//! 2. Each thread calls `register_thread` from its own context to arm a per-thread
//!    timer, and `unregister_thread` (same thread) to tear it down.
//! 3. `disable` disarms every registered timer, so a paused process takes no
//!    SIGPROF at all; `enable` re-arms the timers registered in this session.
//!    Threads may still register while paused: their timer stays disarmed until
//!    `enable`.
//! 4. Teardown: `disarm_all_timers` disarms timers globally (called automatically on
//!    `CtimerSampler` drop). A subsequent `start` is required to sample again; it
//!    disarms any timer an earlier session left armed, and each thread must call
//!    `register_thread` again, which re-arms the timer it kept.

use std::cell::Cell;
use std::io;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::sys::linux::gettid;
use dial9_core::rate_limited;

use libc::{timer_create, timer_delete, timer_gettime, timer_settime};

static INTERVAL_NS: AtomicI64 = AtomicI64::new(0);
/// Whether the engine is started: set by `start`, cleared by
/// `disarm_all_timers`. Threads can only register while this is set.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Whether sampling is paused by `disable`. Separate from `RUNNING` so a
/// paused engine still lets threads register; the signal handler no-ops while
/// this is set (covers a signal already in flight when `disable` disarms).
static PAUSED: AtomicBool = AtomicBool::new(false);

/// A `timer_t` that can cross threads. POSIX timer ids are process-wide, so
/// any thread may `timer_settime` another thread's timer.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TimerId(libc::timer_t);
// SAFETY: a `timer_t` is an opaque kernel id, valid from any thread of the
// process until `timer_delete`.
unsafe impl Send for TimerId {}

/// Every registered thread's timer and the session it last registered in, so
/// `disable` can disarm them all and `enable` re-arms only this session's: a
/// thread that registered only in an earlier session samples again once it
/// calls `register_thread`. Entries leave on `unregister_thread`, or when a
/// toggle finds their thread has exited; a session ending deletes nothing, as a
/// live thread still holds its timer id. Also serializes arming against
/// `timer_delete` in `unregister_thread`, so no timer is armed after it is
/// deleted. Never touched from the signal handler.
static TIMERS: Mutex<Vec<Registered>> = Mutex::new(Vec::new());

/// The current session, bumped by `start` and `disarm_all_timers`. Read and
/// written under the `TIMERS` lock.
static SESSION: AtomicU64 = AtomicU64::new(0);

/// A registry entry: see [`TIMERS`].
#[derive(Clone, Copy)]
struct Registered {
    id: TimerId,
    session: u64,
}

/// The registry is a plain list of entries, still consistent after a panic
/// elsewhere, so a poisoned lock is safe to keep using.
fn timers() -> MutexGuard<'static, Vec<Registered>> {
    TIMERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Arm (`spec` = interval) or disarm (`spec` = zero) one timer.
fn set_timer(t: TimerId, spec: &libc::itimerspec) -> io::Result<()> {
    // SAFETY: `t` is a live timer id (callers hold `TIMERS`, and ids leave it
    // before `timer_delete`); `spec` is a valid reference; `old_value` is null.
    if unsafe { timer_settime(t.0, 0, spec, ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
/// Set every timer in `timers` that `include` selects to `spec`. A timer whose
/// thread exited without `unregister_thread` fails with `ESRCH` and can never
/// fire again, so it is deleted and dropped from the registry instead of
/// failing on every toggle.
fn set_timers(
    timers: &mut Vec<Registered>,
    include: impl Fn(&Registered) -> bool,
    spec: &libc::itimerspec,
    action: &str,
) {
    timers.retain(|entry| {
        if !include(entry) {
            return true;
        }
        match set_timer(entry.id, spec) {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                // SAFETY: `entry.id` is a live timer id from the registry, and
                // its thread has exited, so nothing else uses it.
                if unsafe { timer_delete(entry.id.0) } != 0 {
                    let err = io::Error::last_os_error();
                    rate_limited!(Duration::from_secs(60), {
                        tracing::warn!("ctimer: deleting an exited thread's timer failed: {err}");
                    });
                }
                false
            }
            Err(e) => {
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!("ctimer: {action} a timer failed: {e}");
                });
                true
            }
        }
    });
}

/// One-way flag to tell the signal handler to self-disarm each thread's timer.
static DISARM_REQUESTED: AtomicBool = AtomicBool::new(false);

// libc doesn't define it for musl: https://github.com/rust-lang/libc/pull/3661
const SIGEV_THREAD_ID: libc::c_int = 4;

thread_local! {
    static THREAD_TIMER: Cell<Option<libc::timer_t>> = const { Cell::new(None) };
}

/// Install SIGPROF handler and remember the sampling interval.
///
/// Must be called exactly once, from a single thread, before any `register_thread` calls.
/// Calling again replaces the handler, resets the interval and starts a new session: every
/// timer registered so far is disarmed until its thread calls `register_thread` again.
///
/// # Safety
///
/// `handler` runs in SIGPROF signal context and must be async-signal-safe
/// (no heap allocation, no locks, no panic).
pub unsafe fn start(
    interval_ns: i64,
    handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void),
) -> Result<(), io::Error> {
    if interval_ns <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interval must be positive",
        ));
    }

    // SAFETY: zero-filled `libc::sigaction` is valid before we assign handler fields.
    let mut sa: libc::sigaction = unsafe { mem::zeroed() };
    sa.sa_sigaction = handler as usize;
    sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
    // SAFETY: `sa.sa_mask` points to a valid sigset_t inside `sa`.
    unsafe { libc::sigemptyset(&mut sa.sa_mask) };

    // SAFETY: `sa` is a valid `sigaction`, `oldact` is null (allowed).
    if unsafe { libc::sigaction(libc::SIGPROF, &sa, ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // A new session: threads from an earlier one must register again, so
    // none of their timers may stay armed. Teardown leaves each thread's next
    // SIGPROF to disarm its own timer, which a thread idle since never takes.
    // Every entry is from an earlier session: none can join this one before
    // the lock is released. A SIGPROF generated before this disarm can still
    // land after `RUNNING` is set below; that thread then takes one sample.
    {
        let mut timers = timers();
        SESSION.fetch_add(1, Ordering::Relaxed);
        // SAFETY: a zero-filled `itimerspec` disarms (all-zero interval and value).
        let zero: libc::itimerspec = unsafe { mem::zeroed() };
        set_timers(&mut timers, |_| true, &zero, "disarming on start");
    }
    INTERVAL_NS.store(interval_ns, Ordering::Release);
    DISARM_REQUESTED.store(false, Ordering::Release);
    PAUSED.store(false, Ordering::Release);
    RUNNING.store(true, Ordering::Release);
    Ok(())
}

/// Pause sampling process-wide: disarm every registered timer, so no thread
/// takes SIGPROF until `enable`. Idempotent.
pub fn disable() {
    let mut timers = timers();
    PAUSED.store(true, Ordering::Release);
    // SAFETY: a zero-filled `itimerspec` disarms (all-zero interval and value).
    let zero: libc::itimerspec = unsafe { mem::zeroed() };
    set_timers(&mut timers, |_| true, &zero, "disarming on pause");
}

/// Resume sampling after `disable`: re-arm every timer registered in this
/// session. Idempotent.
pub fn enable() {
    let mut timers = timers();
    PAUSED.store(false, Ordering::Release);
    let spec = interval_spec(INTERVAL_NS.load(Ordering::Acquire));
    let session = SESSION.load(Ordering::Relaxed);
    set_timers(
        &mut timers,
        |entry| entry.session == session,
        &spec,
        "re-arming on resume",
    );
}

/// Requests that all timers are disarmed, and ends the session, so `enable`
/// re-arms only threads that register in a later one. A subsequent `start` is
/// required to sample again.
pub fn disarm_all_timers() {
    let _timers = timers();
    SESSION.fetch_add(1, Ordering::Relaxed);
    DISARM_REQUESTED.store(true, Ordering::Release);
    RUNNING.store(false, Ordering::Release);
}

/// Whether the signal handler should take a sample: started and not paused.
pub fn is_running() -> bool {
    RUNNING.load(Ordering::Acquire) && !PAUSED.load(Ordering::Acquire)
}

pub fn is_disarm_requested() -> bool {
    DISARM_REQUESTED.load(Ordering::Acquire)
}

pub fn interval_ns() -> i64 {
    INTERVAL_NS.load(Ordering::Relaxed)
}

/// Returns the calling thread's timer handle, or `None` if not registered.
///
/// Called from the SIGPROF handler (same thread as the timer) to pass to
/// `timer_getoverrun` for accurate sample weighting.
pub fn current_thread_timer_id() -> Option<libc::timer_t> {
    THREAD_TIMER.with(|c| c.get())
}

/// The `itimerspec` that fires every `interval_ns` of thread CPU time.
fn interval_spec(interval_ns: i64) -> libc::itimerspec {
    let period = libc::timespec {
        tv_sec: interval_ns / 1_000_000_000,
        tv_nsec: interval_ns % 1_000_000_000,
    };
    libc::itimerspec {
        it_interval: period,
        it_value: period,
    }
}

/// Whether `timerid` is armed and fires every `interval_ns`. A failed query
/// reads as `false`, so the caller re-arms and reports any error from that.
///
/// # Safety
///
/// `timerid` must be a live timer from `timer_create`.
unsafe fn is_armed_at(timerid: libc::timer_t, interval_ns: i64) -> bool {
    // SAFETY: zero-filled `libc::itimerspec` is a valid out-parameter.
    let mut cur: libc::itimerspec = unsafe { mem::zeroed() };
    // SAFETY: the caller guarantees `timerid` is live, `cur` is a stack local.
    if unsafe { timer_gettime(timerid, &mut cur) } != 0 {
        return false;
    }
    let want = interval_spec(interval_ns).it_interval;
    let armed = cur.it_value.tv_sec != 0 || cur.it_value.tv_nsec != 0;
    armed && cur.it_interval.tv_sec == want.tv_sec && cur.it_interval.tv_nsec == want.tv_nsec
}

/// Arm `timerid` to fire every `interval_ns`, unless it already does, so a
/// repeated registration does not restart the countdown.
///
/// # Safety
///
/// `timerid` must be a live timer from `timer_create`.
unsafe fn ensure_armed(timerid: libc::timer_t, interval_ns: i64) -> io::Result<()> {
    // SAFETY: the caller guarantees `timerid` is live.
    if unsafe { is_armed_at(timerid, interval_ns) } {
        return Ok(());
    }
    let spec = interval_spec(interval_ns);
    // SAFETY: as above, `spec` is a stack local, `old_value` is null (allowed).
    if unsafe { timer_settime(timerid, 0, &spec, ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Create and arm a per-thread CPU timer for the *calling* thread.
///
/// A thread that kept its timer from an earlier session gets it re-armed: that
/// session's teardown or the next `start` disarms it, and the session may have
/// used another interval. While paused, the timer is left disarmed for
/// `enable` to arm.
pub fn register_thread() -> Result<(), io::Error> {
    if !RUNNING.load(Ordering::Acquire) {
        return Err(io::Error::other("ctimer is not running (call start first)"));
    }
    let interval = INTERVAL_NS.load(Ordering::Acquire);

    if let Some(timerid) = THREAD_TIMER.with(|c| c.get()) {
        // Under the registry lock, like a new timer below. A timer kept from
        // an earlier session joins this one. While paused it stays disarmed,
        // even if the earlier session left it armed, and `enable` arms it.
        let mut timers = timers();
        let session = SESSION.load(Ordering::Relaxed);
        match timers.iter_mut().find(|entry| entry.id == TimerId(timerid)) {
            Some(entry) => entry.session = session,
            None => timers.push(Registered {
                id: TimerId(timerid),
                session,
            }),
        }
        if PAUSED.load(Ordering::Acquire) {
            // SAFETY: a zero-filled `itimerspec` disarms (all-zero interval and value).
            let zero: libc::itimerspec = unsafe { mem::zeroed() };
            return set_timer(TimerId(timerid), &zero);
        }
        // SAFETY: `THREAD_TIMER` holds the timer this thread created; only
        // `unregister_thread` deletes it, and it clears the slot first.
        return unsafe { ensure_armed(timerid, interval) };
    }

    let tid = gettid();

    // SAFETY: Zero-filled `libc::sigevent` is valid before we assign the fields we use.
    let mut sev: libc::sigevent = unsafe { mem::zeroed() };
    sev.sigev_notify = SIGEV_THREAD_ID;
    sev.sigev_signo = libc::SIGPROF;
    sev.sigev_notify_thread_id = tid;
    sev.sigev_value = libc::sigval {
        sival_ptr: tid as *mut libc::c_void,
    };

    let mut timerid: libc::timer_t = ptr::null_mut();
    // SAFETY: `sev` and `timerid` are stack locals, libc may read/write them for this syscall only.
    if unsafe { timer_create(libc::CLOCK_THREAD_CPUTIME_ID, &mut sev, &mut timerid) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // Arm under the registry lock so a concurrent `disable`/`enable` either
    // sees this timer or has already set `PAUSED` for us to read. A thread
    // registering while paused leaves its timer disarmed; `enable` arms it.
    let mut timers = timers();
    let armed = if PAUSED.load(Ordering::Acquire) {
        Ok(())
    } else {
        set_timer(TimerId(timerid), &interval_spec(interval))
    };
    if let Err(err) = armed {
        drop(timers);
        // Best-effort cleanup on failure.
        // SAFETY: same `timerid`, valid to delete after a failed `timer_settime`.
        if unsafe { timer_delete(timerid) } != 0 {
            let cleanup_err = io::Error::last_os_error();
            rate_limited!(Duration::from_secs(60), {
                tracing::warn!(
                    "ctimer: timer_delete after timer_settime failure failed: {cleanup_err}"
                );
            });
        }
        return Err(err);
    }
    timers.push(Registered {
        id: TimerId(timerid),
        session: SESSION.load(Ordering::Relaxed),
    });
    drop(timers);

    THREAD_TIMER.with(|c| c.set(Some(timerid)));
    Ok(())
}

/// Disarm and delete the calling thread's timer. Must run on the thread being
/// unregistered. No-op if never registered.
pub fn unregister_thread() {
    THREAD_TIMER.with(|c| {
        if let Some(t) = c.take() {
            // Leave the registry before `timer_delete`, under its lock, so
            // `enable` can never arm a deleted id.
            let mut timers = timers();
            timers.retain(|entry| entry.id != TimerId(t));
            // SAFETY: zero-filled `libc::itimerspec` disarms the timer (all-zero interval and value).
            let zero: libc::itimerspec = unsafe { mem::zeroed() };
            // Best-effort disarm before delete.
            // SAFETY: `t` is a live `timer_t` from this thread's registration, `zero` is stack-local,
            // `old_value` is null (allowed).
            if unsafe { timer_settime(t, 0, &zero, ptr::null_mut()) } != 0 {
                let err = io::Error::last_os_error();
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!(
                        "ctimer: timer_settime(disarm) failed in unregister_thread: {err}"
                    );
                });
            }
            // SAFETY: `t` is still valid until `timer_delete` succeeds.
            if unsafe { timer_delete(t) } != 0 {
                let err = io::Error::last_os_error();
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!("ctimer: timer_delete failed in unregister_thread: {err}");
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ctimer_state_lock;
    use std::sync::atomic::AtomicU64;

    extern "C" fn dummy_handler(_: libc::c_int, _: *mut libc::siginfo_t, _: *mut libc::c_void) {}

    #[test]
    fn start_rejects_zero_interval() {
        let err = unsafe { start(0, dummy_handler) }.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn start_rejects_negative_interval() {
        let err = unsafe { start(-1, dummy_handler) }.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn register_thread_fails_when_not_running() {
        let _g = ctimer_state_lock();
        RUNNING.store(false, Ordering::Release);
        let err = register_thread().unwrap_err();
        assert!(err.to_string().contains("not running"));
    }

    #[test]
    fn unregister_thread_is_safe_when_not_registered() {
        THREAD_TIMER.with(|c| c.set(None));
        unregister_thread();
        assert!(THREAD_TIMER.with(|c| c.get()).is_none());
    }

    /// The interval `t` fires at, or `None` if it is disarmed.
    fn armed_interval_ns(t: libc::timer_t) -> Option<i64> {
        let mut cur: libc::itimerspec = unsafe { mem::zeroed() };
        assert_eq!(unsafe { libc::timer_gettime(t, &mut cur) }, 0);
        if cur.it_value.tv_sec == 0 && cur.it_value.tv_nsec == 0 {
            return None;
        }
        Some(cur.it_interval.tv_sec * 1_000_000_000 + cur.it_interval.tv_nsec)
    }

    /// A thread CPU timer that delivers no signal, so a test can arm it without
    /// a SIGPROF handler and without the engine's process-wide state, which
    /// other tests in this binary also drive.
    fn silent_thread_timer() -> libc::timer_t {
        let mut sev: libc::sigevent = unsafe { mem::zeroed() };
        sev.sigev_notify = libc::SIGEV_NONE;
        let mut t: libc::timer_t = ptr::null_mut();
        assert_eq!(
            unsafe { timer_create(libc::CLOCK_THREAD_CPUTIME_ID, &mut sev, &mut t) },
            0
        );
        t
    }

    /// A thread keeps its timer across sessions, so registering it in the next
    /// session must leave that timer firing at the next session's interval,
    /// even after the SIGPROF handler disarmed it on the first one's teardown.
    #[rstest::rstest]
    #[case::still_armed(false, 1_000_000)]
    #[case::disarmed_by_teardown(true, 1_000_000)]
    #[case::new_interval(false, 2_000_000)]
    fn ensure_armed_rearms_a_kept_timer(#[case] disarmed: bool, #[case] next_interval_ns: i64) {
        let t = silent_thread_timer();
        // Armed as `register_thread` arms a new timer.
        let first = interval_spec(1_000_000);
        assert_eq!(unsafe { timer_settime(t, 0, &first, ptr::null_mut()) }, 0);
        if disarmed {
            // What the SIGPROF handler does after `disarm_all_timers`.
            let zero: libc::itimerspec = unsafe { mem::zeroed() };
            assert_eq!(unsafe { timer_settime(t, 0, &zero, ptr::null_mut()) }, 0);
        }

        let rearmed = unsafe { ensure_armed(t, next_interval_ns) };
        let armed = armed_interval_ns(t);
        assert_eq!(unsafe { timer_delete(t) }, 0);

        rearmed.expect("re-arm");
        assert_eq!(
            armed,
            Some(next_interval_ns),
            "the kept timer must fire at the new session's interval"
        );
    }

    static SAMPLE_COUNT: AtomicU64 = AtomicU64::new(0);

    /// Counting handler that accounts for timer coalescing.
    ///
    /// On kernels with low `CONFIG_HZ` (e.g. 100) and/or when the process is
    /// already handling SIGPROF, multiple timer expirations coalesce into a
    /// single signal delivery. `timer_getoverrun` reports how many extra
    /// expirations were absorbed, so the "effective" sample count is
    /// `1 + overruns` per delivery. This matches what the real sampler does
    /// (`ctimer_sampler.rs` uses the same scheme for the `period` weight).
    extern "C" fn counting_handler(_: libc::c_int, _: *mut libc::siginfo_t, _: *mut libc::c_void) {
        let overruns = current_thread_timer_id()
            // SAFETY: `timer_getoverrun` is POSIX async-signal-safe; `t` is this
            // thread's live timer handle.
            .map(|t| unsafe { libc::timer_getoverrun(t) }.max(0) as u64)
            .unwrap_or(0);
        SAMPLE_COUNT.fetch_add(1 + overruns, Ordering::Relaxed);
    }

    fn thread_cpu_time_ns() -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    fn burn_cpu(duration_ns: u64) {
        let deadline = thread_cpu_time_ns() + duration_ns;
        let mut acc: u64 = 0;
        while thread_cpu_time_ns() < deadline {
            for i in 0..10_000u64 {
                acc = acc.wrapping_add(i);
            }
        }
        std::hint::black_box(acc);
    }

    #[test]
    fn register_thread_fires_samples_under_cpu_load() {
        let _g = ctimer_state_lock();
        SAMPLE_COUNT.store(0, Ordering::Relaxed);

        // ~1000 samples/sec.
        unsafe { start(1_000_000, counting_handler) }.expect("start");
        register_thread().expect("should register thread");

        // 200ms of thread CPU at 1kHz => ~200 effective samples (after
        // accounting for timer overruns). The timer and the burn both count
        // this thread's CPU time, so CPU contention stretches the burn in
        // wall time without lowering the count. A bar of 150 leaves margin
        // below ~200 and fails if more than a quarter of the samples are lost.
        burn_cpu(200_000_000);

        let count = SAMPLE_COUNT.load(Ordering::Relaxed);

        unregister_thread();

        RUNNING.store(false, Ordering::Release);
        DISARM_REQUESTED.store(false, Ordering::Release);

        assert!(
            count >= 150,
            "expected >=150 effective samples from 200ms of CPU at 1kHz, got {count}"
        );
    }
    /// `disable` must silence the timers themselves, not just make the handler
    /// no-op: `counting_handler` counts every delivered SIGPROF regardless of
    /// pause state. And a thread registering while paused, new or already
    /// registered, must succeed (a new one used to fail, losing that thread's
    /// samples for good) and stay disarmed until `enable`.
    #[test]
    fn pause_disarms_timers_and_still_lets_threads_register() {
        let _g = ctimer_state_lock();
        unsafe { start(1_000_000, counting_handler) }.expect("start");
        register_thread().expect("register main test thread");

        disable();
        // Re-registering an already-registered thread re-arms its timer
        // unless it is already armed; while paused it must stay disarmed.
        register_thread().expect("re-register while paused");
        SAMPLE_COUNT.store(0, Ordering::Relaxed);
        burn_cpu(100_000_000);
        let registered_while_paused = std::thread::spawn(|| {
            let registered = register_thread();
            burn_cpu(50_000_000);
            unregister_thread();
            registered
        })
        .join()
        .expect("paused-registration thread");
        let while_paused = SAMPLE_COUNT.load(Ordering::Relaxed);

        enable();
        burn_cpu(100_000_000);
        let after_resume = SAMPLE_COUNT.load(Ordering::Relaxed);

        unregister_thread();
        RUNNING.store(false, Ordering::Release);
        PAUSED.store(false, Ordering::Release);
        DISARM_REQUESTED.store(false, Ordering::Release);

        registered_while_paused.expect("registering while paused must succeed");
        assert_eq!(while_paused, 0, "no SIGPROF may be delivered while paused");
        assert!(after_resume > 0, "enable must re-arm the timers");
    }

    /// SIGPROF deliveries to the thread whose tid is `WATCHED_TID`, so a test
    /// can count one thread's samples.
    static WATCHED_TID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static WATCHED_HITS: AtomicU64 = AtomicU64::new(0);

    /// Counts deliveries to the watched thread, then does what
    /// `sigprof_handler` does on teardown: once `disarm_all_timers` has run,
    /// the next SIGPROF on a thread disarms that thread's timer.
    extern "C" fn watching_self_disarming_handler(
        _: libc::c_int,
        _: *mut libc::siginfo_t,
        _: *mut libc::c_void,
    ) {
        if gettid() == WATCHED_TID.load(Ordering::Relaxed) {
            WATCHED_HITS.fetch_add(1, Ordering::Relaxed);
        }
        if !is_running()
            && is_disarm_requested()
            && let Some(t) = current_thread_timer_id()
        {
            // SAFETY: this thread's own live timer; a zero spec disarms it.
            unsafe {
                let zero: libc::itimerspec = mem::zeroed();
                timer_settime(t, 0, &zero, ptr::null_mut());
            }
        }
    }

    /// A session ends with `disarm_all_timers`, and per the module docs
    /// (Lifecycle, step 4) a thread samples in a later session only once it
    /// calls `register_thread` again. A thread that registered in session A
    /// and never in session B must stay silent through a pause and resume in
    /// session B: `enable` must not re-arm a timer that only an earlier
    /// session registered.
    #[test]
    fn enable_does_not_rearm_a_thread_registered_only_in_an_earlier_session() {
        use std::sync::mpsc;
        let guard = ctimer_state_lock();
        let (go, wait_go) = mpsc::channel::<()>();
        let (report, reports) = mpsc::channel::<(Option<i64>, u64)>();

        // Session A: thread T registers, as a worker of A's runtime would.
        unsafe { start(1_000_000, watching_self_disarming_handler) }.expect("start session A");
        let t = std::thread::spawn(move || {
            WATCHED_TID.store(gettid(), Ordering::Relaxed);
            register_thread().expect("register in session A");
            let timer = current_thread_timer_id().expect("registered");
            report.send((armed_interval_ns(timer), 0)).unwrap();

            // After session A's teardown, run until the handler disarms T.
            wait_go.recv().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while armed_interval_ns(timer).is_some() && std::time::Instant::now() < deadline {
                burn_cpu(2_000_000);
            }
            report.send((armed_interval_ns(timer), 0)).unwrap();

            // Session B has started, paused and resumed; T never registered in it.
            wait_go.recv().unwrap();
            burn_cpu(100_000_000);
            let hits = WATCHED_HITS.load(Ordering::Relaxed);
            report.send((armed_interval_ns(timer), hits)).unwrap();

            wait_go.recv().unwrap();
            unregister_thread();
        });

        let (in_session_a, _) = reports.recv().expect("session A report");

        // Session A teardown, as `CtimerSampler::drop` does.
        disarm_all_timers();
        go.send(()).unwrap();
        let (after_teardown, _) = reports.recv().expect("teardown report");

        // Session B: a new sampler starts; a recording pause and resume
        // reach ctimer as `disable` then `enable`.
        unsafe { start(1_000_000, watching_self_disarming_handler) }.expect("start session B");
        disable();
        enable();
        WATCHED_HITS.store(0, Ordering::Relaxed);
        go.send(()).unwrap();
        let (in_session_b, hits_in_session_b) = reports.recv().expect("session B report");

        go.send(()).unwrap();
        t.join().expect("thread T");
        RUNNING.store(false, Ordering::Release);
        DISARM_REQUESTED.store(false, Ordering::Release);
        // Release before asserting, so a failure here does not poison the lock
        // for the other tests.
        drop(guard);

        assert_eq!(
            in_session_a,
            Some(1_000_000),
            "precondition: T armed in session A"
        );
        assert_eq!(
            after_teardown, None,
            "precondition: teardown disarmed T's timer"
        );
        assert_eq!(
            (in_session_b, hits_in_session_b),
            (None, 0),
            "session B's enable re-armed a thread that registered only in session A \
             (timer interval ns, SIGPROFs delivered to it over 100ms of its CPU)"
        );
    }

    /// A thread that exits without `unregister_thread` must not stay in the
    /// registry: each later `disable`/`enable` would fail on its timer
    /// (ESRCH, logged as a warning) and the registry would only grow.
    #[test]
    fn toggling_forgets_a_thread_that_exited_without_unregistering() {
        let guard = ctimer_state_lock();
        unsafe { start(1_000_000, counting_handler) }.expect("start");
        let (dead, dead_tid) = std::thread::spawn(|| {
            register_thread().expect("register");
            let timer = current_thread_timer_id().expect("registered") as usize;
            (timer, gettid())
        })
        .join()
        .expect("short-lived thread");
        // `join` returns once the kernel clears the thread's tid, which it
        // does before it releases the thread. Until the release the thread's
        // timer still accepts `timer_settime`, so `disable` would not see it
        // exited. The thread's /proc entry goes at the release.
        let task = format!("/proc/self/task/{dead_tid}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::path::Path::new(&task).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "thread {dead_tid} not released within 5s of join"
            );
            std::thread::yield_now();
        }

        disable();
        enable();
        let still_registered = timers()
            .iter()
            .any(|entry| entry.id == TimerId(dead as libc::timer_t));

        RUNNING.store(false, Ordering::Release);
        DISARM_REQUESTED.store(false, Ordering::Release);
        // Release before asserting, so a failure here does not poison the lock
        // for the other tests.
        drop(guard);

        assert!(
            !still_registered,
            "a thread that exited without unregistering is still in TIMERS after disable/enable"
        );
    }

    /// Companion to `enable_does_not_rearm_a_thread_registered_only_in_an_earlier_session`,
    /// covering the other half of the lifecycle: that test's thread burns CPU
    /// after teardown so the handler self-disarms it. A thread that is idle
    /// (blocked, consuming no CPU) across teardown never takes the SIGPROF
    /// that would disarm it, so its timer is still armed when the next
    /// session's `start` clears `PAUSED`/`DISARM_REQUESTED`. Per the module
    /// docs (Lifecycle, step 4) it must not sample in the new session until
    /// it calls `register_thread` again, so `start` must disarm it.
    #[test]
    fn start_does_not_let_an_earlier_sessions_thread_sample_without_registering() {
        use std::sync::mpsc;
        let guard = ctimer_state_lock();
        let (go, wait_go) = mpsc::channel::<()>();
        let (report, reports) = mpsc::channel::<(Option<i64>, u64)>();

        // Session A: thread T registers, then blocks without burning CPU, so
        // teardown's self-disarm signal never reaches it.
        unsafe { start(1_000_000, watching_self_disarming_handler) }.expect("start session A");
        let t = std::thread::spawn(move || {
            WATCHED_TID.store(gettid(), Ordering::Relaxed);
            register_thread().expect("register in session A");
            let timer = current_thread_timer_id().expect("registered");
            report.send((armed_interval_ns(timer), 0)).unwrap();

            // Session B is running; T never registered in it.
            wait_go.recv().unwrap();
            burn_cpu(100_000_000);
            let hits = WATCHED_HITS.load(Ordering::Relaxed);
            report.send((armed_interval_ns(timer), hits)).unwrap();

            wait_go.recv().unwrap();
            unregister_thread();
        });

        let (in_session_a, _) = reports.recv().expect("session A report");

        // Session A teardown, as `CtimerSampler::drop` does. T is blocked on
        // the channel, so it takes no SIGPROF and its timer stays armed.
        disarm_all_timers();

        // Session B: a new sampler starts. T does not register in it.
        unsafe { start(1_000_000, watching_self_disarming_handler) }.expect("start session B");
        WATCHED_HITS.store(0, Ordering::Relaxed);
        go.send(()).unwrap();
        let (in_session_b, hits_in_session_b) = reports.recv().expect("session B report");

        go.send(()).unwrap();
        t.join().expect("thread T");
        RUNNING.store(false, Ordering::Release);
        PAUSED.store(false, Ordering::Release);
        DISARM_REQUESTED.store(false, Ordering::Release);
        // Release before asserting, so a failure here does not poison the lock
        // for the other tests.
        drop(guard);

        assert_eq!(
            in_session_a,
            Some(1_000_000),
            "precondition: T armed in session A"
        );
        assert_eq!(
            (in_session_b, hits_in_session_b),
            (None, 0),
            "a thread registered only in session A sampled in session B \
             without registering (timer interval ns, SIGPROFs delivered to \
             it over 100ms of its CPU)"
        );
    }
}
