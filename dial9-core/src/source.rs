//! Source trait for abstracting flush-thread data sources.

use std::any::Any;

use crate::collector::CentralCollector;
use crate::encoder::{self, Encodable, ThreadLocalEncoder};
use crate::primitives::sync::Arc;
use crate::primitives::sync::atomic::AtomicU64;

/// Context passed to [`Source::flush`] for recording events into the trace.
///
/// Use [`record_event`] to emit an encodable event, or [`with_encoder`] when
/// you need direct encoder access (e.g. to intern stack frames).
///
/// [`record_event`]: FlushContext::record_event
/// [`with_encoder`]: FlushContext::with_encoder
pub struct FlushContext<'a> {
    collector: &'a Arc<CentralCollector>,
    drain_epoch: &'a AtomicU64,
}

impl std::fmt::Debug for FlushContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlushContext")
            .field(
                "drain_epoch",
                &self.drain_epoch.load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl<'a> FlushContext<'a> {
    pub(crate) fn new(collector: &'a Arc<CentralCollector>, drain_epoch: &'a AtomicU64) -> Self {
        Self {
            collector,
            drain_epoch,
        }
    }

    /// Record an event into the trace from this flush cycle.
    pub fn record_event(&self, event: &dyn Encodable) {
        let _ = encoder::record_encodable_event(event, self.collector, self.drain_epoch);
    }

    /// Record via the thread-local encoder directly.
    ///
    /// Use this when you need encoder-level access, e.g. to call
    /// `enc.intern_stack_frames(..)` before encoding an event.
    pub fn with_encoder(&self, f: impl FnOnce(&mut ThreadLocalEncoder<'_>)) {
        let _ = encoder::with_encoder(f, self.collector, self.drain_epoch);
    }
}

/// A data source drained by the flush thread each cycle.
///
/// Implement this trait to feed custom events into the dial9 trace. Register
/// the source with [`RecorderBuilder::source`] before starting the flush
/// thread; the flush thread calls [`flush`] once per cycle.
///
/// # Panic safety
///
/// The flush thread catches panics from [`flush`](Self::flush) and
/// [`segment_metadata`](Self::segment_metadata) so one source's panic can't
/// poison the flush thread or skip sibling sources' turns. The same instance
/// is reused next cycle, so implementations **must** remain valid after a
/// panic. [`segment_metadata`] fully discards this cycle's metadata on
/// panic; [`flush`] does not. Events already recorded before the panic
/// point still reach the trace.
///
/// Panics from [`on_thread_start`](Self::on_thread_start) and
/// [`on_thread_stop`](Self::on_thread_stop) are caught too, on the thread that
/// starts or stops. A panic in `on_thread_start` counts as a failure to start:
/// [`track_current_thread`] returns an error.
///
/// Each `flush` or `segment_metadata` panic is also marked in the trace's
/// segment metadata, as `dial9.source.<name>.flush_panicked` or
/// `dial9.source.<name>.segment_metadata_panicked` set to `"true"`, where
/// `<name>` is [`name`](Self::name).
///
/// # Locking
///
/// The recorder calls these methods with its source list locked (all but
/// `segment_processor`, called once at build). The [`Dial9Handle`] methods
/// that reach sources take the same lock: [`with_source`],
/// [`with_source_or_insert`], [`track_current_thread`], and dropping the
/// [`ThreadTrackingGuard`] it returns. Implementations must not call any of
/// them from a method of this trait, nor anything built on them, such as
/// attaching or detaching a Tokio runtime: the call deadlocks the calling
/// thread while it holds that lock, so the flush thread blocks on the lock
/// too, whichever thread deadlocked. Recording stops, dropping or shutting
/// down the recorder hangs, and every later [`track_current_thread`] blocks.
///
/// [`flush`]: Source::flush
/// [`segment_metadata`]: Source::segment_metadata
/// [`RecorderBuilder::source`]: crate::recorder::RecorderBuilder::source
/// [`Dial9Handle`]: crate::handle::Dial9Handle
/// [`with_source`]: crate::handle::Dial9Handle::with_source
/// [`with_source_or_insert`]: crate::handle::Dial9Handle::with_source_or_insert
/// [`track_current_thread`]: crate::handle::Dial9Handle::track_current_thread
/// [`ThreadTrackingGuard`]: crate::thread::ThreadTrackingGuard
pub trait Source: Any + Send {
    /// Drain pending data into the trace. Called once per flush cycle while
    /// recording, and once more on the shutdown cycle even while paused, so
    /// data buffered before a pause still reaches the trace.
    ///
    /// A source that takes a reading here, rather than draining what it
    /// buffered, should take none while paused: see
    /// [`on_recording_disabled`](Self::on_recording_disabled).
    fn flush(&mut self, ctx: &FlushContext<'_>);

    /// Diagnostic name for this source (e.g. `"cpu_profile"`, `"sched"`).
    fn name(&self) -> &'static str;

    /// Called when a thread joins the recorder: a Tokio worker's first poll, or
    /// an explicit [`Dial9Handle::track_current_thread`].
    ///
    /// Per-thread sources (e.g. `SchedProfiler`) use this to begin tracking
    /// the current thread. Returns an error if setup fails.
    ///
    /// [`Dial9Handle::track_current_thread`]: crate::handle::Dial9Handle::track_current_thread
    fn on_thread_start(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    /// Called when a thread stops. Per-thread sources use this to stop
    /// tracking the current thread.
    fn on_thread_stop(&mut self) {}

    /// Called when recording turns back on after
    /// [`on_recording_disabled`](Self::on_recording_disabled), before the next
    /// [`flush`](Self::flush). Resume what that call stopped.
    ///
    /// A source is assumed to be producing from construction, so this is not
    /// called when a recorder starts recording: only to resume a source that
    /// was paused. See [`on_recording_disabled`](Self::on_recording_disabled)
    /// for when that happens.
    fn on_recording_enabled(&mut self) {}

    /// Called when recording turns off. Sources that generate data on their
    /// own (an OS sampler, a timer, a kernel ring buffer) should stop it here
    /// and resume it in [`on_recording_enabled`](Self::on_recording_enabled).
    /// The flush loop stops flushing a paused recorder's sources until
    /// shutdown, but nothing else tells a source to stop producing, so a
    /// source that ignores these hooks keeps using CPU while recording is off.
    /// A source that takes a reading in [`flush`](Self::flush) should skip it
    /// from here until [`on_recording_enabled`](Self::on_recording_enabled):
    /// the shutdown flush reaches it while paused too.
    ///
    /// Called from the flush thread on the state transition, so it may run up
    /// to one flush cycle after
    /// [`Recorder::disable`](crate::recording::Recorder::disable). Also called on the
    /// first flush cycle of a recorder built
    /// [`paused`](crate::recorder::RecorderBuilder::paused), and at
    /// registration for a source added while the other sources are paused;
    /// that source then gets the next transition along with them.
    fn on_recording_disabled(&mut self) {}

    /// Append this source's segment-metadata entries to `out` **iff** they have
    /// changed since the last call.
    ///
    /// The flush loop merges only when `out` is non-empty, so appending nothing
    /// on an unchanged cycle keeps steady-state cycles allocation-free. The
    /// default reports a source with no metadata.
    fn segment_metadata(&mut self, out: &mut Vec<(String, String)>) {
        let _ = out;
    }

    /// A segment-processing stage this source's data needs, folded into the
    /// recorder's default pipeline at build. Called once, at build.
    ///
    /// A custom pipeline replaces the default outright and does not pick these
    /// up; you must chain the stage yourself in those cases.
    #[cfg(feature = "pipeline")]
    fn segment_processor(&mut self) -> Option<Box<dyn crate::pipeline::SegmentProcessor>> {
        None
    }
}

/// Which `Source` call [`catch_source_panic`] is guarding, for the warning
/// message on panic.
pub(crate) enum SourceCall {
    Flush,
    SegmentMetadata,
    RecordingToggle(bool),
    ThreadStart,
    ThreadStop,
}

/// Runs a `Source` call, catching a panic so a broken source can't poison the
/// flush thread or skip sibling sources' turns. Warns (rate-limited per source
/// name) on panic; returns whether it panicked.
///
/// Takes `source` itself (rather than a pre-fetched name) so `name()` is
/// only called when it's actually needed, on the panic branch.
pub(crate) fn catch_source_panic(
    source: &mut dyn Source,
    call: SourceCall,
    f: impl FnOnce(&mut dyn Source),
) -> bool {
    let panicked =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut *source))).is_err();
    if panicked {
        let name = source.name();
        // Each arm is its own rate-limit bucket (a separate `rate_limited!`
        // call site). A source panicking in both flush and
        // segment_metadata should warn about both, not have one suppress
        // the other.
        match call {
            SourceCall::Flush => {
                crate::rate_limit::rate_limited!(std::time::Duration::from_secs(60), key = name, {
                    tracing::warn!(
                        source = name,
                        "source panicked during flush; remaining events for this cycle skipped"
                    );
                })
            }
            SourceCall::SegmentMetadata => {
                crate::rate_limit::rate_limited!(std::time::Duration::from_secs(60), key = name, {
                    tracing::warn!(
                        source = name,
                        "source panicked during segment_metadata; metadata skipped"
                    );
                })
            }
            SourceCall::RecordingToggle(enabled) => {
                crate::rate_limit::rate_limited!(std::time::Duration::from_secs(60), key = name, {
                    tracing::warn!(
                        source = name,
                        recording_enabled = enabled,
                        "source panicked handling a recording on/off transition"
                    );
                })
            }
            SourceCall::ThreadStart => {
                crate::rate_limit::rate_limited!(std::time::Duration::from_secs(60), key = name, {
                    tracing::warn!(
                        source = name,
                        "source panicked during on_thread_start; treated as a failed start"
                    );
                })
            }
            SourceCall::ThreadStop => {
                crate::rate_limit::rate_limited!(std::time::Duration::from_secs(60), key = name, {
                    tracing::warn!(
                        source = name,
                        "source panicked during on_thread_stop; thread may be left tracked"
                    );
                })
            }
        }
    }
    panicked
}

/// Start tracking the calling thread with `source`. A panic is an error, like
/// a failed start.
pub(crate) fn start_tracking_thread(source: &mut dyn Source) -> std::io::Result<()> {
    let mut started = Ok(());
    if catch_source_panic(source, SourceCall::ThreadStart, |source| {
        started = source.on_thread_start();
    }) {
        return Err(std::io::Error::other(format!(
            "dial9: source {} panicked in on_thread_start",
            source.name()
        )));
    }
    started
}

/// Stop tracking the calling thread with each of `sources`.
pub(crate) fn stop_tracking_thread(sources: &mut [Box<dyn Source>]) {
    for source in sources {
        catch_source_panic(source.as_mut(), SourceCall::ThreadStop, |source| {
            source.on_thread_stop()
        });
    }
}

/// Collect current segment metadata from every source by calling the
/// change-aware [`Source::segment_metadata`] once each. A freshly-built source
/// reports its metadata on the first call, so this yields the full set.
#[cfg(feature = "test-util")]
pub fn collect_segment_metadata(sources: &mut [Box<dyn Source>]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for source in sources.iter_mut() {
        source.segment_metadata(&mut out);
    }
    out
}
