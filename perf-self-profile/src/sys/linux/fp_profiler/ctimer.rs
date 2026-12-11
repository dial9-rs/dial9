//! Per-thread CPU timer engine, equivalent to async-profiler's `-e ctimer`.
//!
//! Each thread gets its own POSIX timer on its thread CPU-time clock, with
//! `SIGEV_THREAD_ID`, so the timer fires SIGPROF *on that thread* when it has
//! consumed N nanoseconds of CPU time.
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
//! 1. Call `start(interval_ns)` once to install the SIGPROF handler and open a
//!    session.
//! 2. A thread gets its timer from `register_thread`, called on the thread
//!    itself, or from `scan_threads`, which arms one for every thread of the
//!    process that lacks one. One process-wide table keyed by tid holds the
//!    timers, so a thread never has two.
//! 3. `scan_threads` deletes the timers of threads that have exited. Until a
//!    scan has listed the threads, `unregister_thread` deletes the calling
//!    thread's timer; after that, a thread is sampled until it exits.
//! 4. `disable` and `enable` pause sampling without disarming the timers.
//! 5. `stop` ends the session and deletes every timer. A subsequent `start` is
//!    required to sample again.

use std::collections::BTreeMap;
use std::io;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::sys::linux::gettid;
use dial9_core::rate_limited;

use libc::{timer_create, timer_delete, timer_gettime, timer_settime};

static INTERVAL_NS: AtomicI64 = AtomicI64::new(0);
/// Whether sampling is currently enabled. Toggled by `disable`/`enable`.
static RUNNING: AtomicBool = AtomicBool::new(false);

// libc doesn't define it for musl: https://github.com/rust-lang/libc/pull/3661
const SIGEV_THREAD_ID: libc::c_int = 4;

/// A live timer from `timer_create`.
struct ThreadTimer(libc::timer_t);

// SAFETY: a `timer_t` names a process-wide timer: any thread may use it until
// `timer_delete`.
unsafe impl Send for ThreadTimer {}

/// The session's timers.
struct Timers {
    /// From `start` to `stop`. Read under the lock, so no timer is created
    /// after `stop` deleted the rest.
    open: bool,
    /// Each timer, by the tid of the thread it samples.
    by_tid: BTreeMap<libc::pid_t, ThreadTimer>,
    /// Whether a scan listed the threads in this session. Then every thread
    /// is sampled until it exits, as perf's `inherit` samples it, and the
    /// scans, not `unregister_thread`, delete the timers.
    scanned: bool,
}

static TIMERS: Mutex<Timers> = Mutex::new(Timers {
    open: false,
    by_tid: BTreeMap::new(),
    scanned: false,
});

fn timers() -> MutexGuard<'static, Timers> {
    // Every update leaves the table valid, so a panic under the lock leaves
    // nothing to repair.
    TIMERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Install SIGPROF handler, remember the sampling interval and open a session.
///
/// Must be called from a single thread, before any `register_thread` or
/// `scan_threads` calls. Calling again replaces the handler and resets the
/// interval without re-arming existing timers.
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

    INTERVAL_NS.store(interval_ns, Ordering::Release);
    let mut timers = timers();
    timers.open = true;
    timers.scanned = false;
    drop(timers);
    RUNNING.store(true, Ordering::Release);
    Ok(())
}

/// Disable sampling process-wide. Reversible via `enable`. Per-thread timers
/// stay armed and keep firing SIGPROF, but the handler no-ops while paused.
pub fn disable() {
    RUNNING.store(false, Ordering::Release);
}

/// Re-enable sampling after `disable`.
pub fn enable() {
    RUNNING.store(true, Ordering::Release);
}

/// End the session: stop sampling and delete every timer. A SIGPROF still
/// pending from a deleted timer finds sampling stopped. A subsequent `start`
/// is required to sample again.
pub fn stop() {
    RUNNING.store(false, Ordering::Release);
    let mut timers = timers();
    timers.open = false;
    timers.scanned = false;
    for timer in mem::take(&mut timers.by_tid).into_values() {
        delete_timer(timer, "stop");
    }
}

pub fn is_running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

pub fn interval_ns() -> i64 {
    INTERVAL_NS.load(Ordering::Relaxed)
}

/// Expirations of the timer behind `info` that the kernel folded into this
/// signal because the previous one was still pending. Equal to what
/// `timer_getoverrun` returns in the handler, read without the timer handle,
/// which a thread armed by `scan_threads` never sees. 0 for a signal that no
/// POSIX timer sent.
///
/// # Safety
///
/// `info` is null or the `siginfo_t` an `SA_SIGINFO` handler received.
pub unsafe fn signal_overrun(info: *const libc::siginfo_t) -> u64 {
    /// The kernel's `siginfo_t` for a POSIX timer signal (`_sifields._timer`
    /// in `<asm-generic/siginfo.h>`). The `libc` crate has no accessor for
    /// `si_overrun`, and its private mirror of these fields is misaligned.
    #[repr(C)]
    struct TimerSiginfo {
        _si_signo: libc::c_int,
        #[cfg(not(any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6"
        )))]
        _si_errno: libc::c_int,
        si_code: libc::c_int,
        // MIPS swaps `si_code` and `si_errno`.
        #[cfg(any(
            target_arch = "mips",
            target_arch = "mips32r6",
            target_arch = "mips64",
            target_arch = "mips64r6"
        ))]
        _si_errno: libc::c_int,
        // Aligned like the kernel's `_sifields` union, which holds pointers.
        timer: TimerFields,
    }
    #[repr(C)]
    struct TimerFields {
        _si_timerid: libc::c_int,
        si_overrun: libc::c_int,
        _si_sigval: libc::sigval,
    }

    if info.is_null() {
        return 0;
    }
    // SAFETY: the caller passes a kernel-filled `siginfo_t`, which is larger
    // than `TimerSiginfo` and laid out as above for `SI_TIMER`.
    let info = unsafe { &*info.cast::<TimerSiginfo>() };
    if info.si_code != libc::SI_TIMER {
        return 0;
    }
    info.timer.si_overrun.max(0) as u64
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

#[cfg(target_os = "linux")]
/// The CPU-time clock of thread `tid` of this process, in the kernel's
/// encoding (`MAKE_THREAD_CPUCLOCK(tid, CPUCLOCK_SCHED)`), which glibc's
/// `pthread_getcpuclockid` also returns.
fn thread_cpu_clock(tid: libc::pid_t) -> libc::clockid_t {
    const CPUCLOCK_PERTHREAD: libc::clockid_t = 4;
    const CPUCLOCK_SCHED: libc::clockid_t = 2;
    (!tid << 3) | CPUCLOCK_PERTHREAD | CPUCLOCK_SCHED
}

/// Create a timer on `clock` that sends SIGPROF to thread `tid` every
/// `interval_ns` of that clock, and arm it.
fn create_timer(
    clock: libc::clockid_t,
    tid: libc::pid_t,
    interval_ns: i64,
) -> io::Result<ThreadTimer> {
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
    if unsafe { timer_create(clock, &mut sev, &mut timerid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let timer = ThreadTimer(timerid);

    let spec = interval_spec(interval_ns);
    // SAFETY: `timer.0` is from a successful `timer_create`, `spec` is a
    // stack-local reference, `old_value` is null (allowed).
    if unsafe { timer_settime(timer.0, 0, &spec, ptr::null_mut()) } != 0 {
        let err = io::Error::last_os_error();
        delete_timer(timer, "create");
        return Err(err);
    }
    Ok(timer)
}

/// Delete `timer`, which also disarms it. `context` names the caller in the
/// warning a failure logs.
fn delete_timer(timer: ThreadTimer, context: &'static str) {
    // SAFETY: `ThreadTimer` holds a live timer, and taking it by value means
    // nothing else can delete it.
    if unsafe { timer_delete(timer.0) } != 0 {
        let err = io::Error::last_os_error();
        rate_limited!(Duration::from_secs(60), {
            tracing::warn!("ctimer: timer_delete failed in {context}: {err}");
        });
    }
}

/// Create and arm a per-thread CPU timer for the *calling* thread, unless it
/// has one.
pub fn register_thread() -> Result<(), io::Error> {
    let mut timers = timers();
    if !timers.open || !RUNNING.load(Ordering::Acquire) {
        return Err(io::Error::other("ctimer is not running (call start first)"));
    }
    let interval = INTERVAL_NS.load(Ordering::Acquire);
    let tid = gettid();

    if let Some(timer) = timers.by_tid.get(&tid) {
        // SAFETY: the table holds live timers, deleted only once removed from
        // it, under this lock.
        if unsafe { ensure_armed(timer.0, interval) }.is_ok() {
            return Ok(());
        }
        // The timer of an exited thread that had this tid, which no scan has
        // deleted yet: it can no longer be armed.
        if let Some(stale) = timers.by_tid.remove(&tid) {
            delete_timer(stale, "register_thread");
        }
    }

    let timer = create_timer(libc::CLOCK_THREAD_CPUTIME_ID, tid, interval)?;
    timers.by_tid.insert(tid, timer);
    Ok(())
}

/// Disarm and delete the calling thread's timer. Must run on the thread being
/// unregistered. No-op if it has none, or once a scan has listed the threads:
/// then the thread is sampled until it exits, as perf samples it, and the
/// first scan after that deletes the timer.
pub fn unregister_thread() {
    let mut timers = timers();
    if timers.scanned {
        return;
    }
    let removed = timers.by_tid.remove(&gettid());
    drop(timers);
    if let Some(timer) = removed {
        delete_timer(timer, "unregister_thread");
    }
}

#[cfg(target_os = "linux")]
/// What one [`scan_threads`] changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Scan {
    /// Threads given a timer.
    pub added: usize,
    /// Timers deleted because their thread exited.
    pub removed: usize,
    /// Live threads left without a timer because `timer_create` failed.
    pub failed: usize,
    /// CPU time the scanning thread spent listing the threads: what every
    /// scan costs, whether or not anything changed.
    pub listed_in: Duration,
}

#[cfg(target_os = "linux")]
/// The calling thread's CPU time.
fn thread_cpu_time() -> io::Result<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a stack local the call writes.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

#[cfg(target_os = "linux")]
/// Write the tids of this process's threads, from `/proc/self/task`, to
/// `tids` in ascending order.
fn list_threads(tids: &mut Vec<libc::pid_t>) -> io::Result<()> {
    tids.clear();
    for entry in std::fs::read_dir("/proc/self/task")? {
        if let Some(tid) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) {
            tids.push(tid);
        }
    }
    tids.sort_unstable();
    Ok(())
}

#[cfg(target_os = "linux")]
/// Whether `tid` names a live thread of this process, in the caller's pid
/// namespace.
fn thread_alive(tid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing; the call only looks the thread up.
    if unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, 0) } == 0 {
        return true;
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => false,
        // A policy that denies `tgkill`: look the thread up in `/proc`, which
        // `scan_threads` checked is this process's own.
        _ => std::path::Path::new(&format!("/proc/self/task/{tid}")).exists(),
    }
}

#[cfg(target_os = "linux")]
/// Whether `/proc/self` resolves to `pid`, as it does unless `/proc` belongs
/// to another pid namespace (a sandbox that kept the host's), whose tids name
/// no thread of this process.
fn proc_shows_pid(proc_self: &std::path::Path, pid: u32) -> bool {
    proc_self.to_str().and_then(|p| p.parse().ok()) == Some(pid)
}

#[cfg(target_os = "linux")]
/// Give every thread of the process that lacks a timer one, and delete the
/// timers of threads that have exited. `tids` is scratch space, reused across
/// calls. No-op outside a session. Errors, changing nothing, if the threads
/// can't be listed or `/proc` belongs to another pid namespace.
///
/// A thread that exits between the listing and its `timer_create` is skipped.
/// A tid that an exited thread's successor reuses before the next scan keeps
/// the dead thread's timer, so the successor is sampled only once it
/// registers itself. The kernel hands tids out cyclically, so that takes a
/// trip around the whole tid space within one scan interval.
pub fn scan_threads(tids: &mut Vec<libc::pid_t>) -> io::Result<Scan> {
    let proc_self = std::fs::read_link("/proc/self")?;
    if !proc_shows_pid(&proc_self, std::process::id()) {
        return Err(io::Error::other(format!(
            "/proc belongs to another pid namespace: /proc/self is {proc_self:?}, \
             this process is {}",
            std::process::id()
        )));
    }
    let start = thread_cpu_time()?;
    list_threads(tids)?;
    let listed_in = thread_cpu_time()?.saturating_sub(start);
    Ok(Scan {
        listed_in,
        ..apply_listing(tids)
    })
}

#[cfg(target_os = "linux")]
/// The table half of [`scan_threads`], for `tids`, a listing of the threads
/// in ascending order.
fn apply_listing(tids: &[libc::pid_t]) -> Scan {
    let mut result = Scan::default();
    let mut timers = timers();
    if !timers.open {
        return result;
    }
    timers.scanned = true;
    let interval = INTERVAL_NS.load(Ordering::Acquire);

    // Absence from the listing is not enough: a thread may have started after
    // it, and the kernel's listing ends early, or skips threads, when a
    // thread exits while it is being read.
    let exited: Vec<libc::pid_t> = timers
        .by_tid
        .keys()
        .copied()
        .filter(|tid| tids.binary_search(tid).is_err() && !thread_alive(*tid))
        .collect();
    for tid in exited {
        if let Some(timer) = timers.by_tid.remove(&tid) {
            delete_timer(timer, "scan_threads");
            result.removed += 1;
        }
    }

    let mut failure = None;
    for &tid in tids.iter() {
        if timers.by_tid.contains_key(&tid) {
            continue;
        }
        match create_timer(thread_cpu_clock(tid), tid, interval) {
            Ok(timer) => {
                timers.by_tid.insert(tid, timer);
                result.added += 1;
            }
            // The kernel finds no such thread: it exited after the listing.
            Err(e)
                if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ESRCH))
                    && !thread_alive(tid) => {}
            Err(e) => {
                result.failed += 1;
                failure.get_or_insert((tid, e));
            }
        }
    }
    drop(timers);

    if let Some((tid, e)) = failure {
        rate_limited!(Duration::from_secs(60), {
            tracing::warn!(
                "ctimer: {} threads left unsampled, timer_create failed (thread {tid}: {e})",
                result.failed
            );
        });
    }
    result
}

/// Serializes this crate's tests that touch the engine's process-wide state:
/// RUNNING, TIMERS, INTERVAL_NS and the SIGPROF handler. Held by every test
/// that starts a session, directly or through a profiler that runs, or may
/// fall back to, ctimer: ending one session deletes every timer.
#[cfg(test)]
pub(crate) fn test_lock() -> MutexGuard<'static, ()> {
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Tids of the threads that have a timer.
#[cfg(test)]
pub(crate) fn armed_tids() -> Vec<libc::pid_t> {
    timers().by_tid.keys().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize};
    #[cfg(target_os = "linux")]
    use std::{collections::BTreeSet, sync::atomic::AtomicI32, sync::mpsc};

    /// Ends the session when a test exits, even by panicking.
    struct Session;

    impl Session {
        fn start(
            interval_ns: i64,
            handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void),
        ) -> Self {
            unsafe { start(interval_ns, handler) }.expect("start");
            Session
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            stop();
        }
    }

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
        let _g = test_lock();
        stop();
        let err = register_thread().unwrap_err();
        assert!(err.to_string().contains("not running"));
    }

    #[test]
    fn unregister_thread_is_safe_when_not_registered() {
        let _g = test_lock();
        let _session = Session::start(1_000_000, dummy_handler);
        unregister_thread();
        assert!(!timers().by_tid.contains_key(&gettid()));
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

    /// Registering a thread that has a timer must not restart its countdown,
    /// and must leave it firing at the session's interval, even if it was
    /// disarmed or armed at another interval (a second `start`).
    #[rstest::rstest]
    #[case::still_armed(false, 1_000_000)]
    #[case::disarmed(true, 1_000_000)]
    #[case::new_interval(false, 2_000_000)]
    fn ensure_armed_rearms_a_kept_timer(#[case] disarmed: bool, #[case] next_interval_ns: i64) {
        let t = silent_thread_timer();
        // Armed as `register_thread` arms a new timer.
        let first = interval_spec(1_000_000);
        assert_eq!(unsafe { timer_settime(t, 0, &first, ptr::null_mut()) }, 0);
        if disarmed {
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
    /// single signal delivery. The overrun count says how many extra
    /// expirations were absorbed, so the "effective" sample count is
    /// `1 + overruns` per delivery. This matches what the real sampler does
    /// (`ctimer_sampler.rs` uses the same scheme for the `period` weight).
    extern "C" fn counting_handler(
        _: libc::c_int,
        info: *mut libc::siginfo_t,
        _: *mut libc::c_void,
    ) {
        // SAFETY: the kernel passes the signal's `siginfo_t`.
        let overruns = unsafe { signal_overrun(info) };
        SAMPLE_COUNT.fetch_add(1 + overruns, Ordering::Relaxed);
    }

    fn thread_cpu_time_ns(clock: libc::clockid_t) -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(unsafe { libc::clock_gettime(clock, &mut ts) }, 0);
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    fn burn_cpu(duration_ns: u64) {
        let deadline = thread_cpu_time_ns(libc::CLOCK_THREAD_CPUTIME_ID) + duration_ns;
        let mut acc: u64 = 0;
        while thread_cpu_time_ns(libc::CLOCK_THREAD_CPUTIME_ID) < deadline {
            for i in 0..10_000u64 {
                acc = acc.wrapping_add(i);
            }
        }
        std::hint::black_box(acc);
    }

    #[test]
    fn register_thread_fires_samples_under_cpu_load() {
        let _g = test_lock();
        SAMPLE_COUNT.store(0, Ordering::Relaxed);

        // ~1000 samples/sec.
        let session = Session::start(1_000_000, counting_handler);
        register_thread().expect("should register thread");

        // 200ms of CPU => expect ~200 effective samples at 1kHz (after
        // accounting for timer overruns). Threshold kept low for CI runners
        // where CPU contention can drop the observed count significantly.
        burn_cpu(200_000_000);

        let count = SAMPLE_COUNT.load(Ordering::Relaxed);
        drop(session);

        assert!(
            count >= 50,
            "expected >=50 effective samples from 200ms of CPU at 1kHz, got {count}"
        );
    }

    #[cfg(target_os = "linux")]
    /// `thread_cpu_clock(tid)` reads thread `tid`'s CPU time, from any thread.
    #[test]
    fn thread_cpu_clock_reads_another_threads_cpu_time() {
        let own = thread_cpu_time_ns(thread_cpu_clock(gettid()));
        let reference = thread_cpu_time_ns(libc::CLOCK_THREAD_CPUTIME_ID);
        assert!(
            own <= reference,
            "own clock {own} ns ahead of {reference} ns"
        );

        let (tid_tx, tid_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel::<()>();
        let burner = std::thread::spawn(move || {
            burn_cpu(50_000_000);
            tid_tx.send(gettid()).unwrap();
            exit_rx.recv().unwrap();
        });
        let tid = tid_rx.recv().unwrap();
        let burned = thread_cpu_time_ns(thread_cpu_clock(tid));
        exit_tx.send(()).unwrap();
        burner.join().unwrap();
        assert!(
            burned >= 50_000_000,
            "thread {tid} burned 50ms, its clock read {burned} ns"
        );
    }

    /// The overrun count the handler reads from `siginfo_t` is the one
    /// `timer_getoverrun` reports for the same signal.
    #[test]
    fn signal_overrun_matches_timer_getoverrun() {
        static TIMER: AtomicPtr<libc::c_void> = AtomicPtr::new(ptr::null_mut());
        static DELIVERIES: AtomicUsize = AtomicUsize::new(0);
        static OVERRUNS: AtomicU64 = AtomicU64::new(0);
        static MISMATCHES: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn handler(_: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
            let t = TIMER.load(Ordering::Acquire);
            if t.is_null() {
                return;
            }
            // SAFETY: the kernel passes the signal's `siginfo_t`, and `t` is
            // this thread's live timer.
            let (from_info, from_timer) = unsafe {
                (
                    signal_overrun(info),
                    libc::timer_getoverrun(t).max(0) as u64,
                )
            };
            DELIVERIES.fetch_add(1, Ordering::Relaxed);
            OVERRUNS.fetch_add(from_info, Ordering::Relaxed);
            if from_info != from_timer {
                MISMATCHES.fetch_add(1, Ordering::Relaxed);
            }
        }

        let _g = test_lock();
        // Shorter than a kernel tick, so expirations coalesce and overrun.
        let session = Session::start(100_000, handler);
        register_thread().expect("register");
        let timer = timers().by_tid.get(&gettid()).expect("own timer").0;
        TIMER.store(timer, Ordering::Release);
        burn_cpu(100_000_000);
        TIMER.store(ptr::null_mut(), Ordering::Release);
        drop(session);

        let deliveries = DELIVERIES.load(Ordering::Relaxed);
        assert!(deliveries > 0, "no SIGPROF in 100ms of CPU");
        assert_eq!(
            MISMATCHES.load(Ordering::Relaxed),
            0,
            "of {deliveries} signals"
        );
        assert!(
            OVERRUNS.load(Ordering::Relaxed) > 0,
            "no overrun in {deliveries} signals at 10 kHz"
        );
    }

    #[cfg(target_os = "linux")]
    /// Tids of the threads with a timer, from `/proc/self/timers`, whose
    /// entries read `notify: signal/tid.<tid>`, one entry per timer.
    ///
    /// The kernel walks the timers afresh on each `read`, a page at a time,
    /// and adds a new timer at the head of the list, so a timer created or
    /// deleted between two `read`s of one listing makes the second repeat or
    /// skip an entry. Hence the listing is read until two in a row agree.
    fn timer_tids() -> Vec<libc::pid_t> {
        let read = || std::fs::read_to_string("/proc/self/timers").expect("/proc/self/timers");
        let mut listing = read();
        for attempt in 0.. {
            let again = read();
            if again == listing {
                break;
            }
            assert!(attempt < 1000, "/proc/self/timers keeps changing");
            listing = again;
        }
        listing
            .lines()
            .filter_map(|line| line.strip_prefix("notify:")?.trim().split_once("/tid."))
            .map(|(_, tid)| tid.parse().expect("tid in /proc/self/timers"))
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn timers_of(tid: libc::pid_t) -> usize {
        timer_tids().iter().filter(|t| **t == tid).count()
    }

    #[cfg(target_os = "linux")]
    /// A thread parked until dropped, so a test controls when it exits.
    struct Parked {
        tid: libc::pid_t,
        exit: Option<mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(target_os = "linux")]
    impl Parked {
        fn spawn() -> Self {
            Self::spawn_with(|| {})
        }

        fn spawn_with(work: impl FnOnce() + Send + 'static) -> Self {
            let (tid_tx, tid_rx) = mpsc::channel();
            let (exit, exit_rx) = mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                tid_tx.send(gettid()).unwrap();
                work();
                // Returns Err once the sender drops: the signal to exit.
                while exit_rx.recv().is_ok() {}
            });
            Parked {
                tid: tid_rx.recv().unwrap(),
                exit: Some(exit),
                thread: Some(thread),
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Parked {
        /// Returns once the thread is gone: `join` returns when the thread
        /// has cleared its tid, a little before the kernel forgets it. While
        /// a failing test unwinds, leaves the thread be: it may be waiting
        /// for the test, which would then hang instead of failing.
        fn drop(&mut self) {
            drop(self.exit.take());
            if std::thread::panicking() {
                return;
            }
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while thread_alive(self.tid) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "thread {} lingers",
                    self.tid
                );
                std::thread::yield_now();
            }
        }
    }

    #[cfg(target_os = "linux")]
    /// A scan gives a thread that started since the last scan a timer, and
    /// the scan after it exits deletes that timer.
    #[test]
    fn scan_tracks_threads_that_start_and_exit_between_scans() {
        let _g = test_lock();
        let _session = Session::start(1_000_000, dummy_handler);
        let mut tids = Vec::new();
        scan_threads(&mut tids).expect("scan");

        let arrived = Parked::spawn();
        assert_eq!(timers_of(arrived.tid), 0, "armed before any scan");
        let scan = scan_threads(&mut tids).expect("scan");
        assert!(scan.added >= 1, "{scan:?}");
        assert_eq!(scan.failed, 0, "{scan:?}");
        assert_eq!(timers_of(arrived.tid), 1, "the new thread has no timer");

        let tid = arrived.tid;
        drop(arrived);
        assert_eq!(timers_of(tid), 1, "deleted before the next scan");
        let scan = scan_threads(&mut tids).expect("scan");
        assert!(scan.removed >= 1, "{scan:?}");
        assert_eq!(timers_of(tid), 0, "the exited thread kept its timer");
        assert!(!timers().by_tid.contains_key(&tid));
    }

    #[cfg(target_os = "linux")]
    /// A scan deletes the timer of a thread missing from its listing only once
    /// the thread has exited: a thread that registered after the listing, or
    /// that the kernel's listing skipped, is alive.
    #[rstest::rstest]
    fn a_scan_keeps_the_timers_of_live_threads_it_did_not_list(
        #[values(false, true)] registered_after_listing: bool,
    ) {
        let _g = test_lock();
        let _session = Session::start(1_000_000, dummy_handler);
        // Only this thread: a full listing would arm other tests' threads,
        // which may exit before the second scan and count as removed.
        let tids = if registered_after_listing {
            vec![gettid()]
        } else {
            Vec::new()
        };
        let (registered_tx, registered_rx) = mpsc::channel();
        let unlisted = Parked::spawn_with(move || registered_tx.send(register_thread()).unwrap());
        registered_rx.recv().unwrap().expect("register");
        register_thread().expect("register");
        assert!(tids.binary_search(&unlisted.tid).is_err());

        let result = apply_listing(&tids);
        assert_eq!(result.removed, 0, "{result:?}");
        assert_eq!(
            timers_of(unlisted.tid),
            1,
            "a scan deleted a live thread's timer"
        );
        assert_eq!(
            timers_of(gettid()),
            1,
            "a scan deleted a live thread's timer"
        );

        let tid = unlisted.tid;
        drop(unlisted);
        let result = apply_listing(&[]);
        assert_eq!(result.removed, 1, "{result:?}");
        assert_eq!(timers_of(tid), 0, "the exited thread kept its timer");
        assert_eq!(
            timers_of(gettid()),
            1,
            "a scan deleted a live thread's timer"
        );
    }

    #[cfg(target_os = "linux")]
    /// A scan recognises a `/proc` from another pid namespace by where
    /// `/proc/self` points.
    #[rstest::rstest]
    #[case::own("4242", true)]
    #[case::other_namespace("1", false)]
    #[case::not_a_pid("self", false)]
    fn a_scan_requires_this_processs_proc(#[case] proc_self: &str, #[case] own: bool) {
        assert_eq!(proc_shows_pid(std::path::Path::new(proc_self), 4242), own);
    }

    #[cfg(target_os = "linux")]
    /// Once a scan has listed the threads, unregistering leaves the thread
    /// sampled until it exits, as perf does. Before, it deletes the timer.
    #[rstest::rstest]
    fn unregister_thread_keeps_the_timer_once_threads_are_scanned(
        #[values(false, true)] scanned: bool,
    ) {
        let _g = test_lock();
        let _session = Session::start(1_000_000, dummy_handler);
        register_thread().expect("register");
        if scanned {
            scan_threads(&mut Vec::new()).expect("scan");
        }
        unregister_thread();
        assert_eq!(timers_of(gettid()), usize::from(scanned));
    }

    #[cfg(target_os = "linux")]
    /// A session after `stop` arms the threads again.
    #[test]
    fn a_new_session_arms_the_threads_again() {
        let _g = test_lock();
        let parked = Parked::spawn();
        let mut tids = Vec::new();
        for session in 0..2 {
            let _session = Session::start(1_000_000, dummy_handler);
            scan_threads(&mut tids).expect("scan");
            assert_eq!(timers_of(parked.tid), 1, "session {session}");
        }
        assert_eq!(timers_of(parked.tid), 0, "after stop");
    }

    #[cfg(target_os = "linux")]
    /// A thread that registers itself and is found by scans, in either order,
    /// has exactly one timer.
    #[rstest::rstest]
    fn a_thread_has_one_timer_however_it_is_found(#[values(false, true)] scan_first: bool) {
        let _g = test_lock();
        let _session = Session::start(1_000_000, dummy_handler);
        let mut tids = Vec::new();
        let (registered_tx, registered_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let thread = Parked::spawn_with(move || {
            if scan_first {
                go_rx.recv().unwrap();
            }
            registered_tx.send(register_thread()).unwrap();
        });
        if scan_first {
            scan_threads(&mut tids).expect("scan");
            go_tx.send(()).unwrap();
        }
        registered_rx.recv().unwrap().expect("register");
        scan_threads(&mut tids).expect("scan");
        scan_threads(&mut tids).expect("scan");
        assert_eq!(timers_of(thread.tid), 1);
    }

    #[cfg(target_os = "linux")]
    /// `stop` deletes every timer of the session, from scans and
    /// registrations alike, and a scan outside a session arms nothing.
    #[test]
    fn stop_deletes_every_timer() {
        let _g = test_lock();
        let session = Session::start(1_000_000, dummy_handler);
        let parked = Parked::spawn();
        let mut tids = Vec::new();
        scan_threads(&mut tids).expect("scan");
        register_thread().expect("register");
        let armed: BTreeSet<libc::pid_t> = timers().by_tid.keys().copied().collect();
        assert!(armed.contains(&parked.tid) && armed.contains(&gettid()));

        drop(session);
        let left: Vec<_> = timer_tids()
            .into_iter()
            .filter(|t| armed.contains(t))
            .collect();
        assert!(left.is_empty(), "timers left after stop: {left:?}");
        let scan = scan_threads(&mut tids).expect("scan");
        assert_eq!(
            (scan.added, scan.removed, scan.failed),
            (0, 0, 0),
            "{scan:?}"
        );
        assert!(timers().by_tid.is_empty());
        assert!(register_thread().is_err());
    }

    #[cfg(target_os = "linux")]
    /// A timer a scan creates for another thread fires SIGPROF on that
    /// thread, as it uses CPU.
    #[test]
    fn scanned_thread_receives_its_samples() {
        static TARGET: AtomicI32 = AtomicI32::new(0);
        static ON_TARGET: AtomicU64 = AtomicU64::new(0);
        static ELSEWHERE: AtomicU64 = AtomicU64::new(0);
        extern "C" fn handler(_: libc::c_int, _: *mut libc::siginfo_t, _: *mut libc::c_void) {
            if gettid() == TARGET.load(Ordering::Relaxed) {
                ON_TARGET.fetch_add(1, Ordering::Relaxed);
            } else {
                ELSEWHERE.fetch_add(1, Ordering::Relaxed);
            }
        }

        let _g = test_lock();
        let _session = Session::start(1_000_000, handler);
        let (scanned_tx, scanned_rx) = mpsc::channel::<()>();
        let burner = Parked::spawn_with(move || {
            scanned_rx.recv().unwrap();
            burn_cpu(100_000_000);
        });
        TARGET.store(burner.tid, Ordering::Relaxed);
        scan_threads(&mut Vec::new()).expect("scan");
        assert_eq!(timers_of(burner.tid), 1);
        scanned_tx.send(()).unwrap();
        drop(burner);
        assert!(
            ON_TARGET.load(Ordering::Relaxed) >= 2,
            "100ms of CPU on the scanned thread gave {} signals ({} elsewhere)",
            ON_TARGET.load(Ordering::Relaxed),
            ELSEWHERE.load(Ordering::Relaxed),
        );
    }
}
