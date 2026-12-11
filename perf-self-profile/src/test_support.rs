//! Helpers shared by this crate's unit tests.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Serializes unit tests that touch the process-wide ctimer engine: the
/// `SIGPROF` handler, its running, disarm and interval state, and the sample
/// buffer that handler writes.
///
/// `cargo test` runs a binary's tests as threads of one process, so without
/// this a test that installs its own handler, or drops a ctimer sampler (which
/// disarms every thread's CPU timer), stops another test's samples mid-run.
/// Hold it for the whole test, including any profiler that may fall back to
/// ctimer.
pub(crate) fn ctimer_state_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    // A test that panicked while holding it must not fail the rest: each test
    // sets the state it needs before relying on it.
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}
