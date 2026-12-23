//! Thread identity helpers and per-thread source enrollment.

use std::{
    fmt::{Formatter, Result},
    marker::PhantomData,
};

use crate::handle::Dial9Handle;

/// Keeps the calling thread enrolled with the recorder's per-thread sources.
///
/// Dropping it stops tracking, so hold it for as long as the thread should be profiled.
#[must_use = "dropping the guard stops tracking this thread"]
pub struct ThreadTrackingGuard {
    handle: Dial9Handle,
    // Perf events are keyed by `gettid()` and the ctimer timer lives in a
    // thread-local, so the guard has to drop on the thread that created it.
    _not_send: PhantomData<*const ()>,
}

impl ThreadTrackingGuard {
    pub(crate) fn new(handle: Dial9Handle) -> Self {
        Self {
            handle,
            _not_send: PhantomData,
        }
    }
}

impl std::fmt::Debug for ThreadTrackingGuard {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        f.debug_struct("ThreadTrackingGuard")
            .finish_non_exhaustive()
    }
}

impl Drop for ThreadTrackingGuard {
    fn drop(&mut self) {
        let Some(shared) = self.handle.shared() else {
            return;
        };
        let stopped = shared.with_sources_mut(crate::source::stop_tracking_thread);
        if stopped.is_none() {
            crate::rate_limited!(std::time::Duration::from_secs(60), {
                tracing::warn!("sources lock poisoned, thread left tracked");
            });
        }
    }
}

/// OS thread ID (tid) of the calling thread.
///
/// `gettid()` on Linux/Android, `pthread_getthreadid_np()` on FreeBSD, and a
/// stable per-thread counter elsewhere. Allocation-free, so it is safe to call
/// from the allocator hook. On hot paths prefer [`cached_tid`], which pays the
/// syscall once per thread.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn current_tid() -> u32 {
    // SAFETY: gettid takes no args and only returns the caller's tid.
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

/// [`current_tid`], read once per thread and cached: a thread's tid never
/// changes, and `gettid` is a real syscall on Linux.
///
/// Allocation-free (const-initialized thread local), so it is as
/// hook-safe as [`current_tid`] itself.
pub fn cached_tid() -> u32 {
    use std::cell::Cell;
    thread_local! {
        static TID: Cell<u32> = const { Cell::new(0) };
    }
    TID.with(|tid| {
        let cached = tid.get();
        if cached != 0 {
            return cached;
        }
        let fresh = current_tid();
        tid.set(fresh);
        fresh
    })
}

#[cfg(target_os = "freebsd")]
pub fn current_tid() -> u32 {
    // SAFETY: pthread_getthreadid_np takes no arguments and returns the
    // calling kernel thread's id.
    unsafe { libc::pthread_getthreadid_np() as u32 }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
pub fn current_tid() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local! { static TID: u32 = NEXT.fetch_add(1, Ordering::Relaxed); }
    TID.with(|t| *t)
}

#[cfg(test)]
mod tid_tests {
    use super::*;

    #[test]
    fn cached_tid_matches_current_tid_and_is_stable() {
        assert_eq!(cached_tid(), current_tid());
        assert_eq!(cached_tid(), cached_tid());
        let other = std::thread::spawn(|| (cached_tid(), current_tid()))
            .join()
            .unwrap();
        assert_eq!(other.0, other.1);
        assert_ne!(other.0, cached_tid(), "tids must differ across threads");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::MemoryBuffer;
    use crate::recorder::recorder;
    use crate::source::{FlushContext, Source};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(target_os = "freebsd")]
    #[test]
    fn freebsd_tid_matches_kernel_thread_id() {
        // SAFETY: pthread_getthreadid_np has no preconditions.
        let expected = unsafe { libc::pthread_getthreadid_np() as u32 };
        assert_eq!(current_tid(), expected);
    }

    #[derive(Default)]
    struct Counts {
        started: AtomicUsize,
        stopped: AtomicUsize,
    }

    struct CountingSource {
        counts: Arc<Counts>,
        fails: bool,
    }

    impl Source for CountingSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {}

        fn name(&self) -> &'static str {
            "counting"
        }

        fn on_thread_start(&mut self) -> std::io::Result<()> {
            if self.fails {
                return Err(std::io::Error::other("no room for this thread"));
            }
            self.counts.started.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn on_thread_stop(&mut self) {
            self.counts.stopped.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_recorder(
        sources: impl IntoIterator<Item = CountingSource>,
    ) -> crate::recording::Recorder {
        let mut builder = recorder(MemoryBuffer::new(64 * 1024).expect("writer"));
        for source in sources {
            builder = builder.source(source);
        }
        builder.build()
    }

    #[test]
    fn guard_tracks_the_thread_until_it_drops() {
        let counts = Arc::new(Counts::default());
        let rec = counting_recorder([CountingSource {
            counts: Arc::clone(&counts),
            fails: false,
        }]);

        let guard = rec.handle().track_current_thread().expect("track");
        assert_eq!(counts.started.load(Ordering::SeqCst), 1);
        assert_eq!(counts.stopped.load(Ordering::SeqCst), 0);

        drop(guard);
        assert_eq!(counts.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failing_source_rolls_back_the_started_ones() {
        let counts = Arc::new(Counts::default());
        let rec = counting_recorder([
            CountingSource {
                counts: Arc::clone(&counts),
                fails: false,
            },
            CountingSource {
                counts: Arc::clone(&counts),
                fails: true,
            },
        ]);

        let err = rec
            .handle()
            .track_current_thread()
            .expect_err("second source fails");
        assert_eq!(err.to_string(), "no room for this thread");
        // The one that did start was stopped again: no half-tracked thread.
        assert_eq!(counts.started.load(Ordering::SeqCst), 1);
        assert_eq!(counts.stopped.load(Ordering::SeqCst), 1);
    }

    /// Panics in `on_thread_stop`, and in `on_thread_start` when told to.
    struct PanickingSource {
        panic_on_start: bool,
    }

    impl Source for PanickingSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {}

        fn name(&self) -> &'static str {
            "panicking"
        }

        fn on_thread_start(&mut self) -> std::io::Result<()> {
            assert!(!self.panic_on_start, "intentional on_thread_start panic");
            Ok(())
        }

        fn on_thread_stop(&mut self) {
            panic!("intentional on_thread_stop panic");
        }
    }

    #[test]
    fn a_source_panicking_on_start_rolls_back_the_started_ones() {
        let counts = Arc::new(Counts::default());
        let rec = recorder(MemoryBuffer::new(64 * 1024).expect("writer"))
            .source(CountingSource {
                counts: Arc::clone(&counts),
                fails: false,
            })
            .source(PanickingSource {
                panic_on_start: true,
            })
            .build();

        rec.handle()
            .track_current_thread()
            .expect_err("second source panics");
        assert_eq!(counts.started.load(Ordering::SeqCst), 1);
        assert_eq!(counts.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_source_panicking_on_stop_does_not_skip_the_others() {
        let counts = Arc::new(Counts::default());
        let rec = recorder(MemoryBuffer::new(64 * 1024).expect("writer"))
            .source(PanickingSource {
                panic_on_start: false,
            })
            .source(CountingSource {
                counts: Arc::clone(&counts),
                fails: false,
            })
            .build();

        drop(rec.handle().track_current_thread().expect("track"));
        assert_eq!(counts.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn disabled_handle_hands_back_an_inert_guard() {
        let guard = Dial9Handle::disabled()
            .track_current_thread()
            .expect("inert guard");
        drop(guard);
    }
}
