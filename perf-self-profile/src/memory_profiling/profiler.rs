//! `MemoryProfiler::install()` — the install-once entry point.

use crate::memory_profiling::config::MemoryProfilingConfig;
use crate::memory_profiling::ring::RingBuffers;
#[cfg(feature = "test-util")]
use crate::memory_profiling::ring::{DEFAULT_MAX_FRAMES, RawAlloc};

use crate::memory_profiling::source::MemoryProfileSource;
use crate::unwinder::Unwinder;
use dial9_core::handle::Dial9Handle;
use std::sync::{Arc, OnceLock};

/// Producer-side liveset: maps allocation address → `(size, timestamp_ns)`.
///
/// See [`MemoryProfilerInner::liveset`] for the rationale on `Arc<...>` and
/// `FxBuildHasher`.
pub(crate) type Liveset =
    scc::HashIndex<u64, (u64, u64), dial9_trace_format::encoder::FxBuildHasher>;

/// Process-global state for the active memory profiler.
///
/// Published via `OnceLock` exactly once per process. Never reclaimed
/// because any thread's allocator hook may be reading this.
pub(crate) struct MemoryProfilerInner {
    pub(crate) unwinder: Unwinder,
    /// Keeps `SharedState` alive while the profiler is active, and gates
    /// sampling: see [`is_sampling`](Self::is_sampling).
    pub(crate) handle: Dial9Handle,
    pub(crate) rings: Arc<RingBuffers>,
    pub(crate) sample_rate_bytes: u64,
    /// Producer-side liveset: maps allocation address → (size, timestamp_ns).
    /// `None` when liveset tracking is disabled, avoiding any overhead.
    /// Whether liveset tracking is on is determined by `liveset.is_some()`
    /// — there is no separate boolean flag.
    ///
    /// **Why `Arc<HashIndex>`?** `scc::HashIndex` *is* `Clone`, but the impl
    /// is a *deep clone*: it iterates every entry and reinserts into a brand
    /// new index with independent state (see `scc-2.x` `impl Clone for
    /// HashIndex`). To share one map across all producer threads we need
    /// reference-counted shared ownership, hence the `Arc`. This is unlike
    /// e.g. `dashmap::DashMap` whose `Clone` is a shallow `Arc::clone`.
    ///
    /// **Why `FxBuildHasher`?** `scc` calls the `BuildHasher` per operation
    /// (no internal hash caching — see `scc::hash_table::HashTable::hash`).
    /// For a `u64` pointer key the default `RandomState`/SipHash-1-3 is
    /// ~10–25 ns; `FxHash`'s multiply-shift is ~1–2 ns, and that cost
    /// applies to **every** dealloc when liveset is on (`peek_with` always
    /// hashes regardless of hit/miss). Pointer alignment-bit skew is not a
    /// concern at scc's bucket granularity for the hit rates we see here.
    ///
    /// **Known limitation:** the map is currently unbounded. A service that
    /// leaks sampled allocations indefinitely will grow this map without
    /// limit. The size is bounded in practice by the live sampled allocation
    /// count: at the default 512 KiB sample rate and a 10 GiB live heap,
    /// expect ~20K entries (≈1.3 MiB including scc overhead). Adding a
    /// `max_liveset_entries` cap is tracked as a follow-up; see
    /// `docs/design/memory-profiling.md` §7.
    pub(crate) liveset: Option<Arc<Liveset>>,
    pub(crate) rng_seed: Option<u64>,
}

impl MemoryProfilerInner {
    /// Whether new allocations should be sampled: recording is on. False
    /// while paused, after a permanent failure, and after shutdown, so none of
    /// those pay for the sampling countdown or stack walks.
    #[inline]
    pub(crate) fn is_sampling(&self) -> bool {
        self.handle.is_enabled()
    }
}

/// Process-global handle to the installed memory profiler.
pub(crate) static ACTIVE: OnceLock<MemoryProfilerInner> = OnceLock::new();

/// Returns `true` if the memory profiler has been installed in this process.
///
/// Note: This check is racy. If you need to conditionally install the profiler,
/// call `install()` directly and handle `InstallError::AlreadyInstalled`.
pub fn is_installed() -> bool {
    ACTIVE.get().is_some()
}

/// Push a synthetic `RawAlloc` into the installed profiler's queue.
///
/// Returns `false` if the profiler is not installed or the queue is full.
/// Intended for integration tests that verify the source→trace pipeline.
#[cfg(feature = "test-util")]
pub fn push_test_alloc(addr: u64, size: u64, ts_ns: u64) -> bool {
    let Some(inner) = ACTIVE.get() else {
        return false;
    };
    let mut frames = [0u64; DEFAULT_MAX_FRAMES];
    frames[0] = 0xDEAD;
    frames[1] = 0xBEEF;
    let raw = RawAlloc {
        tid: dial9_core::thread::current_tid(),
        size,
        addr,
        ts_ns,
        frames,
        frame_count: 2,
    };
    inner.rings.alloc_queue.push(raw).is_ok()
}

/// Errors that can occur during [`MemoryProfiler::install`].
#[derive(Debug)]
#[non_exhaustive]
pub enum InstallError {
    /// `install()` was already called once for this process.
    AlreadyInstalled,
    /// The SIGSEGV handler used by the FP unwinder failed to install.
    Unwinder(std::io::Error),
    /// The frame-pointer self-test run at install time indicates this
    /// binary was not built with `-C force-frame-pointers=yes`; allocation
    /// stacks would be near-empty and useless for profiling.
    #[non_exhaustive]
    MissingFramePointers {
        frames_captured: usize,
        expected_min: usize,
    },
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyInstalled => {
                f.write_str("memory profiler already installed in this process")
            }
            Self::Unwinder(e) => write!(f, "failed to install SIGSEGV handler for unwinder: {e}"),
            Self::MissingFramePointers {
                frames_captured,
                expected_min,
            } => write!(
                f,
                "memory profiler self-test captured only {frames_captured} stack frames \
                 (expected at least {expected_min}); this binary is likely missing \
                 `-C force-frame-pointers=yes`. Add it to `[build] rustflags` in \
                 `.cargo/config.toml`."
            ),
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyInstalled => None,
            Self::Unwinder(e) => Some(e),
            Self::MissingFramePointers { .. } => None,
        }
    }
}

/// Memory profiler entry point.
///
/// Use `MemoryProfiler::from_config(cfg).install(handle)` or
/// `MemoryProfiler::with_defaults().install(handle)`.
///
/// Install is permanent for the life of the process.
///
/// # Requirements
/// - Frame pointers: allocation stacks are captured with a frame-pointer
///   unwinder, so the binary must be built with
///   `-C force-frame-pointers=yes`. [`install`](Self::install) runs a
///   self-test for this and returns
///   [`InstallError::MissingFramePointers`] instead of silently
///   installing a profiler whose allocation stacks would be near-empty
///   and useless; see
///   [`fail_on_missing_frame_pointers`](crate::memory_profiling::MemoryProfilingConfig::fail_on_missing_frame_pointers)
///   to downgrade this to a warning instead. A failed self-test always
///   logs a `tracing::warn!`, regardless of that setting.
/// - [`Dial9Allocator`](crate::memory_profiling::Dial9Allocator) must be
///   installed as the `#[global_allocator]` for allocations to reach the
///   sampling hook.
#[derive(Debug)]
pub struct MemoryProfiler {
    config: MemoryProfilingConfig,
}

impl MemoryProfiler {
    /// Build a profiler from a [`MemoryProfilingConfig`].
    pub fn from_config(config: MemoryProfilingConfig) -> Self {
        Self { config }
    }

    /// Build a profiler with default configuration.
    pub fn with_defaults() -> Self {
        Self::from_config(MemoryProfilingConfig::default())
    }

    /// Install the profiler with the given handle.
    ///
    /// Requires a binary built with `-C force-frame-pointers=yes`, checked
    /// by a self-test run here; see the
    /// [type-level requirements](MemoryProfiler#requirements) and
    /// [`InstallError::MissingFramePointers`].
    ///
    /// On a disconnected handle, install is a no-op (returns `Ok` but does
    /// not publish state). `ACTIVE.get()` remains `None` so the allocator
    /// hook short-circuits. A connected-but-paused recorder installs
    /// normally, so sampling starts when recording is enabled.
    pub fn install(self, handle: Dial9Handle) -> Result<MemoryProfilerGuard, InstallError> {
        if !handle.is_connected() {
            return Ok(MemoryProfilerGuard { _private: () });
        }

        let unwinder = Unwinder::install().map_err(InstallError::Unwinder)?;

        match unwinder.self_test_frame_pointers() {
            Ok(self_test) if !self_test.passed() => {
                tracing::warn!(
                    frames_captured = self_test.frames_captured,
                    expected_min = self_test.expected_min,
                    fail_on_missing_frame_pointers = self.config.fail_on_missing_frame_pointers(),
                    "frame-pointer self-test failed; this binary is likely missing \
                     -C force-frame-pointers=yes"
                );
                if self.config.fail_on_missing_frame_pointers() {
                    return Err(InstallError::MissingFramePointers {
                        frames_captured: self_test.frames_captured,
                        expected_min: self_test.expected_min,
                    });
                }
            }
            // Frameless leaves do not affect allocation stacks: `capture` runs
            // inside the allocator hook, so every frame above it has made a
            // call and carries a frame record under `non-leaf`.
            Ok(_) => {}
            // Inconclusive (thread spawn failed, or the self-test panicked) --
            // not evidence of missing frame pointers, so this doesn't affect
            // whether install() proceeds. Logged so the cause isn't silently
            // discarded.
            Err(e) => tracing::warn!(
                "frame-pointer self-test could not run: {e}; proceeding without \
                 verifying frame pointers"
            ),
        }

        let rings = Arc::new(RingBuffers::new(
            self.config.ring_capacity(),
            // Free queue is sized 8× the alloc queue — see
            // `DEFAULT_FREE_QUEUE_CAPACITY` in `ring.rs` for the rationale.
            self.config.ring_capacity() * 8,
        ));

        let liveset = if self.config.track_liveset() {
            Some(Arc::new(scc::HashIndex::with_capacity_and_hasher(
                0,
                dial9_trace_format::encoder::FxBuildHasher::default(),
            )))
        } else {
            None
        };
        // Clone the Arc for the consolidator (`MemoryProfileSource`) so it
        // can service shutdown-flagged frees by doing the liveset peek/remove
        // on its own healthy thread. See `source.rs::handle_free`.
        let source_liveset = liveset.as_ref().map(Arc::clone);

        let inner = MemoryProfilerInner {
            unwinder,
            handle: handle.clone(),
            rings: Arc::clone(&rings),
            sample_rate_bytes: self.config.sample_rate_bytes(),
            liveset,
            rng_seed: self.config.rng_seed(),
        };

        ACTIVE
            .set(inner)
            .map_err(|_| InstallError::AlreadyInstalled)?;

        // Registered once: `ACTIVE.set` above already refuses a second install.
        handle.with_source_or_insert(
            || MemoryProfileSource::new(rings, source_liveset, self.config.sample_rate_bytes()),
            |_| (),
        );

        Ok(MemoryProfilerGuard { _private: () })
    }
}

/// RAII guard returned by [`MemoryProfiler::install`].
///
/// Dropping does **NOT** uninstall the profiler — install is permanent.
#[must_use = "dropping the guard does not uninstall the profiler; bind it to keep the install lifetime explicit"]
pub struct MemoryProfilerGuard {
    pub(crate) _private: (),
}

impl std::fmt::Debug for MemoryProfilerGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryProfilerGuard")
            .finish_non_exhaustive()
    }
}
