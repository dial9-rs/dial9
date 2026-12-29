use crate::buffer::{BufferMode, SegmentWriter};
use crate::flush_loop::run_flush_loop;
use crate::handle::{ControlCommand, Dial9Handle, InstallGlobalHandleError};
use crate::primitives::sync::{Arc, Mutex};
use crate::primitives::{sync::mpsc, thread::JoinHandle};
use crate::recorder::SoleRecorderGuard;
use crate::shared_state::SharedState;
use std::time::Duration;

/// The background worker thread and its stop signal.
///
/// Present only when a segment-processing pipeline is configured.
#[cfg(feature = "pipeline")]
pub(crate) struct WorkerHandle {
    shutdown: Option<tokio::sync::oneshot::Sender<Duration>>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(feature = "pipeline")]
impl WorkerHandle {
    /// Wrap the worker's shutdown sender and join handle.
    pub(crate) fn new(
        shutdown: tokio::sync::oneshot::Sender<Duration>,
        thread: JoinHandle<()>,
    ) -> Self {
        Self {
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }
}

/// Owns the recording state: the [`Dial9Handle`], the flush thread, and (with
/// the `pipeline` feature) the background worker.
///
/// This is an RAII guard: dropping it flushes remaining events, seals the final
/// segment, and stops the worker. For a bounded drain of the background worker
/// (symbolize, compress, upload) call [`graceful_shutdown`](Self::graceful_shutdown)
/// instead.
pub struct Recorder {
    handle: Dial9Handle,
    flush_thread: Option<JoinHandle<()>>,
    /// Hooks run once, with the handle, on the first `enable()`.
    recording_start_hooks: Mutex<Vec<RecordingStartHook>>,
    /// Held while this is the process's recorder. Dropping it frees the slot.
    sole_recorder: Option<SoleRecorderGuard>,
    #[cfg(feature = "pipeline")]
    worker: Option<WorkerHandle>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("enabled", &self.handle.is_enabled())
            .field("recording", &self.flush_thread.is_some())
            .finish_non_exhaustive()
    }
}

/// A hook run once, with the live [`Dial9Handle`], when the recorder first
/// enables recording.
pub type RecordingStartHook = Box<dyn FnOnce(&Dial9Handle) + Send>;

impl Recorder {
    /// Create a recorder from an existing handle and flush thread.
    pub(crate) fn new(handle: Dial9Handle, flush_thread: Option<JoinHandle<()>>) -> Self {
        Self {
            handle,
            flush_thread,
            recording_start_hooks: Mutex::new(Vec::new()),
            sole_recorder: None,
            #[cfg(feature = "pipeline")]
            worker: None,
        }
    }

    /// Hold the process's recorder slot for this recorder's lifetime.
    pub(crate) fn hold_process(&mut self, guard: crate::recorder::SoleRecorderGuard) {
        self.sole_recorder = Some(guard);
    }

    /// Install the one-shot hooks to run on the first `enable()`.
    pub(crate) fn set_recording_start_hooks(&self, hooks: Vec<RecordingStartHook>) {
        *self.recording_start_hooks.lock().unwrap() = hooks;
    }

    /// Start recording over `shared`: build the recording [`Dial9Handle`], spawn
    /// the flush thread that drains the bus into `writer`, and own its lifecycle.
    ///
    /// The flush-thread control channel is created and owned internally; reach
    /// the handle via [`handle`](Self::handle).
    ///
    /// `thread_init` runs once on the flush thread before the loop and returns
    /// a teardown closure run after it — use it to register/unregister the
    /// thread with a runtime's profiler.
    ///
    /// Pass `None` for `flush_metrics_sink` to discard flush metrics.
    pub(crate) fn start<M, Init, Teardown>(
        shared: Arc<SharedState>,
        writer: SegmentWriter<M>,
        flush_metrics_sink: Option<metrique::writer::BoxEntrySink>,
        thread_init: Init,
    ) -> Self
    where
        M: BufferMode + Send + 'static,
        Init: FnOnce() -> Teardown + Send + 'static,
        Teardown: FnOnce(),
    {
        let (control_tx, control_rx) = mpsc::sync_channel(1);
        let handle = Dial9Handle::enabled(shared.clone(), control_tx);
        let flush_metrics_sink =
            flush_metrics_sink.unwrap_or_else(metrique::writer::sink::DevNullSink::boxed);
        let flush_thread = crate::primitives::thread::spawn_named("dial9-flush", move || {
            // The flush thread is latency-tolerant; lower its priority.
            #[cfg(target_os = "linux")]
            // SAFETY: nice() is a simple syscall with no memory-safety
            // implications; lowering priority is always permitted unprivileged.
            unsafe {
                let _ = libc::nice(10);
            }
            let teardown = thread_init();
            run_flush_loop(control_rx, &shared, &flush_metrics_sink, writer);
            teardown();
        });
        Self::new(handle, Some(flush_thread))
    }

    /// The recording handle for this recorder.
    pub fn handle(&self) -> &Dial9Handle {
        &self.handle
    }

    /// Publish this recorder's handle as the process-global one.
    ///
    /// When set, [`Dial9Handle::current`] resolves on every thread in the
    /// process. When not set, it resolves only on threads a runtime integration
    /// has installed a handle on.
    ///
    /// Returns [`InstallGlobalHandleError`] and changes nothing if another handle
    /// is already installed: two live globals would split one process's events
    /// across two traces. A recorder clears its own when it stops, so a later
    /// install succeeds.
    ///
    /// ```no_run
    /// use dial9_core::buffer::MemoryBuffer;
    /// use dial9_core::handle::Dial9Handle;
    /// use dial9_core::recorder::recorder;
    /// use dial9_trace_format::TraceEvent;
    ///
    /// #[derive(TraceEvent)]
    /// struct Tick {
    ///     #[traceevent(timestamp)]
    ///     timestamp_ns: u64,
    /// }
    ///
    /// let rec = recorder(MemoryBuffer::new(1 << 20)?).build();
    /// rec.install_global_handle()?;
    ///
    /// std::thread::spawn(|| {
    ///     // reachable here, with no handle plumbed in
    ///     Dial9Handle::current().record_event(Tick { timestamp_ns: 0 });
    /// });
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    pub fn install_global_handle(&self) -> Result<(), InstallGlobalHandleError> {
        crate::handle::set_global_handle(self.handle.clone())
    }

    /// Attach the background worker to this recorder, so its lifecycle is tied
    /// to the recorder's (drained on `graceful_shutdown`, stopped on drop).
    #[cfg(feature = "pipeline")]
    pub(crate) fn attach_worker(&mut self, worker: WorkerHandle) {
        self.worker = Some(worker);
    }

    crate::test_util_pub! {
        /// The shared recording state.
        fn shared(&self) -> Option<&Arc<SharedState>> {
            self.handle.shared()
        }
    }

    /// Monotonic start time of the recorder in nanoseconds.
    pub fn start_time(&self) -> Option<u64> {
        self.shared().map(|s| s.start_time_ns())
    }

    /// Enable recording.
    pub fn enable(&self) {
        self.handle.enable();
        if !self.handle.is_enabled() {
            return;
        }
        // Run the one-shot start hooks now that the handle is live and
        // recording. Draining leaves them run-once across repeated enables.
        let hooks = std::mem::take(&mut *self.recording_start_hooks.lock().unwrap());
        for hook in hooks {
            hook(&self.handle);
        }
    }

    /// Disable recording and profilers' sampling. See
    /// [`Dial9Handle::disable`] for when sampling stops and what is kept.
    pub fn disable(&self) {
        self.handle.disable();
    }

    /// Flush remaining events, seal the final segment, and join the flush thread.
    ///
    /// Call this before dropping any runtime state that owns worker threads, so
    /// that their thread-local buffers have already been flushed to the central
    /// collector.
    pub(crate) fn stop_flush_thread(&mut self) {
        // Clear the global before the blocking flush below, otherwise other threads
        // keep resolving it and recording into buffers that nothing will drain.
        if let Some(shared) = self.handle.shared() {
            crate::handle::clear_global_handle_for(shared);
        }

        // Drain the calling thread's local buffer — it won't get a thread-stop
        // hook, so any unflushed events would be lost otherwise.
        if let Some(shared) = self.handle.shared() {
            crate::encoder::drain_to_collector(&shared.collector);
        }

        // Tell the flush thread to do a final flush + finalize, then exit.
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        if let Some(tx) = self.handle.control_tx()
            && tx.send(ControlCommand::FinalizeAndStop(ack_tx)).is_ok()
        {
            let _ = ack_rx.recv();
        }
        if let Some(t) = self.flush_thread.take() {
            let _ = t.join();
        }

        // Stop is permanent from here: recording off, enable() and new
        // attaches refused. Nothing drains sources once the flush thread is
        // gone, so release them and whatever they own.
        if let Some(shared) = self.handle.shared() {
            shared.mark_stopped();
            shared.clear_sources();
        }

        // Runtime threads drop their handle in a thread-stop hook, but the
        // thread that attached the runtime gets no such hook and would hold a
        // handle to a stopped recorder for the rest of its life. The handle
        // stays if it belongs to another recorder.
        crate::handle::clear_tl_handle_for(&self.handle);
    }

    /// Flush remaining events, seal the final segment, and (with `pipeline`)
    /// wait for the background worker to drain within `timeout`, including
    /// blocking work its processors started. Work still running when `timeout`
    /// runs out, such as a symbolize or gzip call, is not waited for: the rest
    /// of that segment's pipeline does not run, the abandoned work runs on only
    /// while the process does, and a disk segment stays in its directory for
    /// the next recorder there.
    ///
    /// Call this after any runtime that owns worker threads has been dropped, so
    /// their thread-local buffers have already been flushed. Consumes the
    /// recorder so `Drop` becomes a no-op.
    ///
    /// Failures during draining are logged.
    pub fn graceful_shutdown(mut self, timeout: Duration) {
        // `timeout` only bounds the worker drain, which exists under `pipeline`.
        #[cfg(not(feature = "pipeline"))]
        let _ = timeout;

        // 1. Flush + finalize the last segment.
        self.stop_flush_thread();

        // 2. Signal the worker to drain, then join it.
        #[cfg(feature = "pipeline")]
        if let Some(w) = &mut self.worker {
            if let Some(tx) = w.shutdown.take() {
                let _ = tx.send(timeout);
            }
            if let Some(t) = w.thread.take()
                && let Err(e) = t.join()
            {
                tracing::error!(target: "dial9", panic = ?e, "worker thread panicked during shutdown");
            }
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // 1. Flush + finalize. Idempotent, so a prior graceful_shutdown/stop is fine.
        self.stop_flush_thread();

        // 2. Hard shutdown: drop the sender without sending — the worker sees a
        // closed channel and exits without draining. For a graceful drain, call
        // graceful_shutdown() instead.
        #[cfg(feature = "pipeline")]
        if let Some(w) = &mut self.worker {
            w.shutdown.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{DiskBuffer, MemoryBuffer};
    use crate::recorder::recorder;
    use crate::source::{FlushContext, Source};
    use crate::test_support::{decode_segment_metadata, sealed_segment};
    use dial9_trace_format::decoder::{DecodedFrameRef, Decoder};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    // ── Test fixtures ────────────────────────────────────────────────

    /// Poll `condition` until it's true, instead of sleeping a fixed
    /// duration and hoping enough flush cycles ran in that window: adapts to
    /// actual scheduling speed rather than assuming it, on any machine.
    fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) {
        let start = Instant::now();
        while !condition() {
            assert!(
                start.elapsed() < timeout,
                "condition not met within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    struct PanickingFlushSource {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }
    impl PanickingFlushSource {
        /// Returns the source and a counter of how many times `flush` has
        /// run, so a test can wait for N panics instead of a fixed sleep.
        fn new(name: &'static str) -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    name,
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }
    impl Source for PanickingFlushSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            panic!("PanickingFlushSource({}) intentionally panics", self.name);
        }
        fn name(&self) -> &'static str {
            self.name
        }
    }

    /// Panics in `flush` only once armed, counting the armed calls.
    struct ArmedFlushPanicSource {
        name: &'static str,
        armed: Arc<AtomicBool>,
        armed_calls: Arc<AtomicUsize>,
    }
    impl ArmedFlushPanicSource {
        /// Returns the source, its arm switch, and its armed-call counter.
        fn new(name: &'static str) -> (Self, Arc<AtomicBool>, Arc<AtomicUsize>) {
            let armed = Arc::new(AtomicBool::new(false));
            let armed_calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    name,
                    armed: armed.clone(),
                    armed_calls: armed_calls.clone(),
                },
                armed,
                armed_calls,
            )
        }
    }
    impl Source for ArmedFlushPanicSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {
            if self.armed.load(Ordering::Relaxed) {
                self.armed_calls.fetch_add(1, Ordering::Relaxed);
                panic!("ArmedFlushPanicSource({}) intentionally panics", self.name);
            }
        }
        fn name(&self) -> &'static str {
            self.name
        }
    }

    /// Like [`PanickingFlushSource`], but only panics on its first `flush`
    /// call, so a test can observe a later, non-panicking cycle.
    struct FlushPanicsOnceSource {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }
    impl FlushPanicsOnceSource {
        /// Returns the source and a counter of how many times `flush` has
        /// run, so a test can wait for a specific call count instead of
        /// sleeping.
        fn new(name: &'static str) -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    name,
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }
    impl Source for FlushPanicsOnceSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                panic!(
                    "FlushPanicsOnceSource({}) intentionally panics on its first flush",
                    self.name
                );
            }
        }
        fn name(&self) -> &'static str {
            self.name
        }
    }

    struct PanickingMetadataSource {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }
    impl PanickingMetadataSource {
        /// Returns the source and a counter of how many times
        /// `segment_metadata` has run, so a test can wait for N panics
        /// instead of a fixed sleep.
        fn new(name: &'static str) -> (Self, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    name,
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }
    impl Source for PanickingMetadataSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {}
        fn segment_metadata(&mut self, out: &mut Vec<(String, String)>) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            out.push((
                format!("{}.partial", self.name),
                "should not survive".to_string(),
            ));
            panic!(
                "PanickingMetadataSource({}) intentionally panics",
                self.name
            );
        }
        fn name(&self) -> &'static str {
            self.name
        }
    }

    struct HealthyMetadataSource {
        name: &'static str,
    }
    impl Source for HealthyMetadataSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {}
        fn segment_metadata(&mut self, out: &mut Vec<(String, String)>) {
            out.push((format!("{}.key", self.name), "healthy-value".to_string()));
        }
        fn name(&self) -> &'static str {
            self.name
        }
    }

    /// Counts `on_recording_enabled`/`on_recording_disabled` calls. Stands in
    /// for a source with its own self-driven sampling (an OS timer, a perf
    /// fd) that must be told to start and stop, not just left undrained.
    #[derive(Default)]
    struct ToggleCounts {
        enabled: AtomicUsize,
        disabled: AtomicUsize,
        /// Flush cycles run; a flush runs every cycle while recording.
        flushes: AtomicUsize,
    }
    struct RecordingToggleSource {
        counts: Arc<ToggleCounts>,
    }
    impl RecordingToggleSource {
        fn new() -> (Self, Arc<ToggleCounts>) {
            let counts = Arc::new(ToggleCounts::default());
            (
                Self {
                    counts: counts.clone(),
                },
                counts,
            )
        }
    }
    impl Source for RecordingToggleSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {
            self.counts.flushes.fetch_add(1, Ordering::Relaxed);
        }
        fn on_recording_enabled(&mut self) {
            self.counts.enabled.fetch_add(1, Ordering::Relaxed);
        }
        fn on_recording_disabled(&mut self) {
            self.counts.disabled.fetch_add(1, Ordering::Relaxed);
        }
        fn name(&self) -> &'static str {
            "recording_toggle"
        }
    }

    #[derive(Debug, dial9_trace_format::TraceEvent)]
    struct MarkerEvent {
        #[traceevent(timestamp)]
        timestamp_ns: u64,
    }

    /// Records the `source` field of every WARN event seen while active.
    struct SourceWarnSubscriber {
        warned_sources: Arc<Mutex<Vec<String>>>,
    }

    struct SourceFieldVisitor(Option<String>);
    impl tracing::field::Visit for SourceFieldVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "source" {
                self.0 = Some(value.to_string());
            }
        }
        fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
    }

    impl tracing::Subscriber for SourceWarnSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = SourceFieldVisitor(None);
            event.record(&mut visitor);
            if let Some(name) = visitor.0 {
                self.warned_sources.lock().unwrap().push(name);
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    // ── Tests ────────────────────────────────────────────────────────

    /// A panicking `Source::flush` doesn't stop `run_flush_loop` from
    /// returning normally, so `teardown()` runs as it would for any clean stop.
    #[test]
    fn source_panic_does_not_skip_thread_teardown() {
        let teardown_ran = Arc::new(AtomicBool::new(false));
        let teardown_ran_for_thread = teardown_ran.clone();

        let writer = MemoryBuffer::builder()
            .max_total_size(1024 * 1024)
            .max_segment_size(256)
            .build()
            .unwrap();

        let (source, calls) = PanickingFlushSource::new("panicking");
        let mut recorder = recorder(writer)
            .source(source)
            .on_recording_thread_start(move || {
                let teardown_ran_for_thread = teardown_ran_for_thread.clone();
                move || {
                    teardown_ran_for_thread.store(true, Ordering::Relaxed);
                }
            })
            .build();
        recorder.handle().enable();

        // Wait for the panicking source to actually run at least once
        // before asking the flush thread to stop.
        wait_until(
            || calls.load(Ordering::Relaxed) >= 1,
            Duration::from_secs(5),
        );
        recorder.stop_flush_thread();

        assert!(
            teardown_ran.load(Ordering::Relaxed),
            "teardown() should still run after a Source panic during flush, but it was skipped"
        );
    }

    /// A panicking `Source::segment_metadata` must not corrupt sibling
    /// sources' entries for the same cycle, and its own partial push must
    /// not survive. Healthy and panicking sources alternate so a panic
    /// truncates both an empty and a non-empty entry list.
    #[test]
    fn source_panic_during_segment_metadata_skips_only_that_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = DiskBuffer::single_file(dir.path().join("trace.bin")).expect("writer");

        let (panicking_a, _calls_a) = PanickingMetadataSource::new("panicking_a");
        let (panicking_b, _calls_b) = PanickingMetadataSource::new("panicking_b");
        let recorder = recorder(writer)
            .source(panicking_a)
            .source(HealthyMetadataSource { name: "healthy_a" })
            .source(panicking_b)
            .source(HealthyMetadataSource { name: "healthy_b" })
            .build();
        recorder.handle().enable();
        // A trivial marker event: `finalize()` discards a segment that never
        // held a real event, so without this the metadata-only segment
        // below would never get sealed at all.
        recorder
            .handle()
            .record_event(MarkerEvent { timestamp_ns: 0 });
        recorder.graceful_shutdown(Duration::ZERO);

        let bytes = std::fs::read(sealed_segment(dir.path())).expect("read segment");
        let entries = decode_segment_metadata(&bytes);

        for healthy in ["healthy_a", "healthy_b"] {
            assert_eq!(
                entries.get(&format!("{healthy}.key")).map(String::as_str),
                Some("healthy-value"),
                "{healthy}'s metadata must survive a panicking source in the same cycle"
            );
        }
        for panicking in ["panicking_a", "panicking_b"] {
            assert!(
                !entries.contains_key(&format!("{panicking}.partial")),
                "{panicking}'s partial push must not survive in the cycle's metadata"
            );
            assert_eq!(
                entries
                    .get(&format!(
                        "dial9.source.{panicking}.segment_metadata_panicked"
                    ))
                    .map(String::as_str),
                Some("true"),
                "the trace itself should record that {panicking} panicked"
            );
        }
    }

    /// A `flush` panic must also warn of possibly-missing events, not just a
    /// `segment_metadata` panic: `run_flush_loop` reports it into the
    /// *next* cycle's segment metadata, since metadata is collected before
    /// `flush_once` runs each cycle.
    #[test]
    fn flush_panic_is_recorded_in_next_cycles_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = DiskBuffer::single_file(dir.path().join("trace.bin")).expect("writer");

        let (source, calls) = FlushPanicsOnceSource::new("panicking_flush_once");
        let recorder = recorder(writer).source(source).build();
        recorder.handle().enable();
        recorder
            .handle()
            .record_event(MarkerEvent { timestamp_ns: 0 });

        // Wait for a second flush call: the first one's panic marker is
        // only drained into metadata at the top of the *next* cycle, so
        // this proves that cycle actually ran before checking the trace.
        wait_until(
            || calls.load(Ordering::Relaxed) >= 2,
            Duration::from_secs(5),
        );
        recorder.graceful_shutdown(Duration::ZERO);

        let bytes = std::fs::read(sealed_segment(dir.path())).expect("read segment");
        let entries = decode_segment_metadata(&bytes);

        assert_eq!(
            entries
                .get("dial9.source.panicking_flush_once.flush_panicked")
                .map(String::as_str),
            Some("true"),
            "a flush panic must be reported in a later cycle's segment metadata"
        );
    }

    /// A flush panic on the exit cycle has no next cycle to report it, so the
    /// exit path must write it into the final metadata. Retries until only the
    /// exit cycle's flush panicked: an earlier panic is reported the normal way.
    #[test]
    fn flush_panic_on_exit_cycle_is_recorded_via_teardown() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().expect("tempdir");
            let writer = DiskBuffer::single_file(dir.path().join("trace.bin")).expect("writer");

            let (source, armed, armed_calls) = ArmedFlushPanicSource::new("panicking_on_exit");
            let recorder = recorder(writer).source(source).build();
            recorder
                .handle()
                .record_event(MarkerEvent { timestamp_ns: 0 });
            armed.store(true, Ordering::Relaxed);
            recorder.graceful_shutdown(Duration::ZERO);

            if armed_calls.load(Ordering::Relaxed) != 1 {
                continue;
            }

            let bytes = std::fs::read(sealed_segment(dir.path())).expect("read segment");
            let entries = decode_segment_metadata(&bytes);

            assert_eq!(
                entries
                    .get("dial9.source.panicking_on_exit.flush_panicked")
                    .map(String::as_str),
                Some("true"),
                "a flush panic on the exit cycle itself must still reach the trace, \
                 even though there is no next cycle to report it in normally"
            );
            return;
        }
        panic!("no attempt isolated a flush panic to the exit cycle");
    }

    /// Two distinct sources panicking during `flush` in the same cycle must
    /// each be warned about: `catch_source_panic`'s rate limiting is keyed
    /// per source name, so one source's warning can't suppress the other's
    /// through their shared `flush_sources` call site.
    #[test]
    fn distinct_panicking_flush_sources_are_each_warned_about() {
        let warned_sources = Arc::new(Mutex::new(Vec::new()));
        let subscriber_source = warned_sources.clone();

        let writer = MemoryBuffer::builder()
            .max_total_size(1024 * 1024)
            .max_segment_size(256)
            .build()
            .unwrap();

        let (source_a, calls_a) = PanickingFlushSource::new("panicking_flush_a");
        let (source_b, calls_b) = PanickingFlushSource::new("panicking_flush_b");
        let mut recorder = recorder(writer)
            .source(source_a)
            .source(source_b)
            .on_recording_thread_start(move || {
                // Scoped to just the flush thread: a global subscriber would
                // collide with other tests' tracing state.
                let guard = tracing::subscriber::set_default(SourceWarnSubscriber {
                    warned_sources: subscriber_source.clone(),
                });
                move || drop(guard)
            })
            .build();
        recorder.handle().enable();

        // Wait for several repeat panics from both sources, not just one:
        // the assertion below needs proof the rate limit suppressed a
        // repeat, which a single panic can't demonstrate.
        const MIN_CYCLES: usize = 5;
        wait_until(
            || {
                calls_a.load(Ordering::Relaxed) >= MIN_CYCLES
                    && calls_b.load(Ordering::Relaxed) >= MIN_CYCLES
            },
            Duration::from_secs(5),
        );
        recorder.stop_flush_thread();

        let warned_sources = warned_sources.lock().unwrap();
        assert!(
            warned_sources.iter().any(|s| s == "panicking_flush_a"),
            "expected a warning naming panicking_flush_a, got {warned_sources:?}"
        );
        assert!(
            warned_sources.iter().any(|s| s == "panicking_flush_b"),
            "expected a warning naming panicking_flush_b \u{2014} it must not be suppressed by \
             panicking_flush_a's rate limit, got {warned_sources:?}"
        );
        // Both sources panicked at least MIN_CYCLES times above; more than
        // one warning per source would mean the 60s per-key rate limit
        // isn't suppressing repeats.
        assert_eq!(
            warned_sources.len(),
            2,
            "expected exactly one warning per source (rate limit should suppress repeats \
             within the 60s window), got {warned_sources:?}"
        );
    }

    /// Same property as `distinct_panicking_flush_sources_are_each_warned_about`,
    /// for the `segment_metadata` call site.
    #[test]
    fn distinct_panicking_metadata_sources_are_each_warned_about() {
        let warned_sources = Arc::new(Mutex::new(Vec::new()));
        let subscriber_source = warned_sources.clone();

        let writer = MemoryBuffer::builder()
            .max_total_size(1024 * 1024)
            .max_segment_size(256)
            .build()
            .unwrap();

        let (source_a, calls_a) = PanickingMetadataSource::new("panicking_metadata_a");
        let (source_b, calls_b) = PanickingMetadataSource::new("panicking_metadata_b");
        let mut recorder = recorder(writer)
            .source(source_a)
            .source(source_b)
            .on_recording_thread_start(move || {
                // Scoped to just the flush thread: a global subscriber would
                // collide with other tests' tracing state.
                let guard = tracing::subscriber::set_default(SourceWarnSubscriber {
                    warned_sources: subscriber_source.clone(),
                });
                move || drop(guard)
            })
            .build();
        recorder.handle().enable();

        // Wait for several repeat panics from both sources, not just one:
        // the assertion below needs proof the rate limit suppressed a
        // repeat, which a single panic can't demonstrate.
        const MIN_CYCLES: usize = 5;
        wait_until(
            || {
                calls_a.load(Ordering::Relaxed) >= MIN_CYCLES
                    && calls_b.load(Ordering::Relaxed) >= MIN_CYCLES
            },
            Duration::from_secs(5),
        );
        recorder.stop_flush_thread();

        let warned_sources = warned_sources.lock().unwrap();
        assert!(
            warned_sources.iter().any(|s| s == "panicking_metadata_a"),
            "expected a warning naming panicking_metadata_a, got {warned_sources:?}"
        );
        assert!(
            warned_sources.iter().any(|s| s == "panicking_metadata_b"),
            "expected a warning naming panicking_metadata_b \u{2014} it must not be suppressed by \
             panicking_metadata_a's rate limit, got {warned_sources:?}"
        );
        // Both sources panicked at least MIN_CYCLES times above; more than
        // one warning per source would mean the 60s per-key rate limit
        // isn't suppressing repeats.
        assert_eq!(
            warned_sources.len(),
            2,
            "expected exactly one warning per source (rate limit should suppress repeats \
             within the 60s window), got {warned_sources:?}"
        );
    }

    #[test]
    fn sources_are_told_about_each_recording_transition_exactly_once() {
        let writer = MemoryBuffer::builder()
            .max_total_size(1024 * 1024)
            .max_segment_size(256)
            .build()
            .unwrap();

        let (source, counts) = RecordingToggleSource::new();
        let mut recorder = recorder(writer).source(source).paused().build();
        let load = |c: &AtomicUsize| c.load(Ordering::Relaxed);

        wait_until(|| load(&counts.disabled) == 1, Duration::from_secs(5));

        recorder.handle().enable();
        wait_until(|| load(&counts.enabled) == 1, Duration::from_secs(5));
        // Many recording cycles pass without another enable call.
        let flushes = load(&counts.flushes);
        wait_until(
            || load(&counts.flushes) >= flushes + 20,
            Duration::from_secs(5),
        );
        assert_eq!(
            load(&counts.enabled),
            1,
            "a steady enabled state must not re-call on_recording_enabled every cycle"
        );

        recorder.handle().disable();
        wait_until(|| load(&counts.disabled) == 2, Duration::from_secs(5));

        // The shutdown cycle runs with recording off: no further transitions.
        recorder.stop_flush_thread();
        assert_eq!(load(&counts.enabled), 1);
        assert_eq!(load(&counts.disabled), 2);
    }

    /// A source with data buffered at the moment recording is disabled (the
    /// tail of the last capture) must have that data drained on shutdown, even
    /// though shutdown happens while paused: the exit cycle flushes sources
    /// whatever the recording state.
    #[test]
    fn shutdown_while_paused_flushes_buffered_source_data() {
        struct BufferedSource {
            buffered: Arc<AtomicBool>,
            flushes: Arc<AtomicUsize>,
            disabled: Arc<AtomicUsize>,
        }
        impl Source for BufferedSource {
            fn flush(&mut self, _ctx: &FlushContext<'_>) {
                self.flushes.fetch_add(1, Ordering::Relaxed);
                self.buffered.store(false, Ordering::Relaxed);
            }
            fn on_recording_disabled(&mut self) {
                self.disabled.fetch_add(1, Ordering::Relaxed);
                // Samples taken before the pause, still sitting in the source.
                self.buffered.store(true, Ordering::Relaxed);
            }
            fn name(&self) -> &'static str {
                "buffered"
            }
        }

        let buffered = Arc::new(AtomicBool::new(false));
        let flushes = Arc::new(AtomicUsize::new(0));
        let disabled = Arc::new(AtomicUsize::new(0));
        let recorder = recorder(MemoryBuffer::new(1 << 20).expect("writer"))
            .source(BufferedSource {
                buffered: buffered.clone(),
                flushes: flushes.clone(),
                disabled: disabled.clone(),
            })
            .build();
        wait_until(
            || flushes.load(Ordering::Relaxed) >= 1,
            Duration::from_secs(5),
        );

        recorder.disable();
        // The pause has synced: the source was told, and holds buffered data.
        wait_until(
            || disabled.load(Ordering::Relaxed) == 1,
            Duration::from_secs(5),
        );
        assert!(buffered.load(Ordering::Relaxed));
        let flushes_before_shutdown = flushes.load(Ordering::Relaxed);

        recorder.graceful_shutdown(Duration::ZERO);

        assert!(
            !buffered.load(Ordering::Relaxed)
                && flushes.load(Ordering::Relaxed) > flushes_before_shutdown,
            "shutdown while paused must drain buffered source data \
             (buffered={}, flushes {} -> {})",
            buffered.load(Ordering::Relaxed),
            flushes_before_shutdown,
            flushes.load(Ordering::Relaxed),
        );
    }

    /// Sampling stops up to one flush cycle after `disable()`, and a sample a
    /// source takes in that window stays buffered in it and reaches the trace
    /// after the next `enable()` with its original timestamp. This retention
    /// is the documented behavior (see `Dial9Handle::disable`); the test pins
    /// it by reading the sample back from the sealed trace.
    #[test]
    fn samples_buffered_after_disable_are_written_after_reenable() {
        #[derive(Debug, dial9_trace_format::TraceEvent)]
        struct TailSample {
            #[traceevent(timestamp)]
            timestamp_ns: u64,
        }

        struct PendingSource {
            /// Timestamp of a sample taken after `disable()` returned and
            /// buffered in the source, or 0 for none. Set from the toggle
            /// hook, which runs after `disable()` returns, to keep the test
            /// deterministic.
            pending_ts: Arc<AtomicU64>,
            emitted: Arc<AtomicBool>,
            flushes: Arc<AtomicUsize>,
            disabled: Arc<AtomicUsize>,
        }
        impl Source for PendingSource {
            fn flush(&mut self, ctx: &FlushContext<'_>) {
                self.flushes.fetch_add(1, Ordering::Relaxed);
                let ts = self.pending_ts.swap(0, Ordering::Relaxed);
                if ts != 0 {
                    ctx.record_event(&TailSample { timestamp_ns: ts });
                    self.emitted.store(true, Ordering::Relaxed);
                }
            }
            fn on_recording_disabled(&mut self) {
                self.disabled.fetch_add(1, Ordering::Relaxed);
                self.pending_ts
                    .store(crate::clock::clock_monotonic_ns(), Ordering::Relaxed);
            }
            fn name(&self) -> &'static str {
                "pending"
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let writer = DiskBuffer::single_file(dir.path().join("trace.bin")).expect("writer");
        let pending_ts = Arc::new(AtomicU64::new(0));
        let emitted = Arc::new(AtomicBool::new(false));
        let flushes = Arc::new(AtomicUsize::new(0));
        let disabled = Arc::new(AtomicUsize::new(0));
        let recorder = recorder(writer)
            .source(PendingSource {
                pending_ts: pending_ts.clone(),
                emitted: emitted.clone(),
                flushes: flushes.clone(),
                disabled: disabled.clone(),
            })
            .build();
        wait_until(
            || flushes.load(Ordering::Relaxed) >= 1,
            Duration::from_secs(5),
        );

        recorder.disable();
        wait_until(
            || disabled.load(Ordering::Relaxed) == 1,
            Duration::from_secs(5),
        );
        let tail_ts = pending_ts.load(Ordering::Relaxed);
        assert_ne!(tail_ts, 0);

        recorder.enable();
        wait_until(|| emitted.load(Ordering::Relaxed), Duration::from_secs(5));
        recorder.graceful_shutdown(Duration::ZERO);

        let bytes = std::fs::read(sealed_segment(dir.path())).expect("read segment");
        let mut dec = Decoder::new(&bytes).expect("a trace");
        let mut tail_timestamps = Vec::new();
        while let Some(frame) = dec.next_frame_ref().expect("decode frame") {
            if let DecodedFrameRef::Event {
                type_id,
                timestamp_ns,
                ..
            } = frame
                && dec.registry().get(type_id).map(|s| s.name()) == Some("TailSample")
            {
                tail_timestamps.push(timestamp_ns);
            }
        }
        assert_eq!(
            tail_timestamps,
            vec![tail_ts],
            "a sample buffered after disable() returned must reach the trace after \
             re-enable, with its original timestamp, as Dial9Handle::disable documents"
        );
    }

    /// Panics in one of the per-thread hooks, which run under the `sources`
    /// lock like `with_source` closures do.
    struct PanickingThreadHookSource {
        panic_on_start: bool,
    }
    impl Source for PanickingThreadHookSource {
        fn flush(&mut self, _ctx: &FlushContext<'_>) {}
        fn on_thread_start(&mut self) -> std::io::Result<()> {
            assert!(!self.panic_on_start, "intentional on_thread_start panic");
            Ok(())
        }
        fn on_thread_stop(&mut self) {
            panic!("intentional on_thread_stop panic");
        }
        fn name(&self) -> &'static str {
            "panicking_thread_hook"
        }
    }

    /// Run `trigger`, which panics under the `sources` lock, on a live
    /// recorder. The flush thread must keep running its cycles, and the events
    /// recorded before and after the panic must both reach the trace.
    fn assert_recording_survives(panic_on_start: bool, trigger: impl FnOnce(&Dial9Handle)) {
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = DiskBuffer::single_file(dir.path().join("trace.bin")).expect("writer");
        let (healthy, counts) = RecordingToggleSource::new();
        let recorder = recorder(writer)
            .source(PanickingThreadHookSource { panic_on_start })
            .source(healthy)
            .build();
        let handle = recorder.handle();

        handle.record_event(MarkerEvent { timestamp_ns: 1 });
        trigger(handle);
        handle.record_event(MarkerEvent { timestamp_ns: 2 });

        // Two more: the first can belong to a cycle that already held the lock.
        let flushes = counts.flushes.load(Ordering::Relaxed);
        wait_until(
            || counts.flushes.load(Ordering::Relaxed) >= flushes + 2,
            Duration::from_secs(5),
        );
        recorder.graceful_shutdown(Duration::ZERO);

        let bytes = std::fs::read(sealed_segment(dir.path())).expect("read segment");
        let mut markers = Vec::new();
        Decoder::new(&bytes)
            .expect("a trace")
            .for_each_event(|event| {
                if event.name == "MarkerEvent" {
                    markers.push(event.timestamp_ns);
                }
            })
            .expect("decode trace");
        assert_eq!(markers, vec![1, 2]);
    }

    #[test]
    fn with_source_panic_reaches_the_caller_and_recording_goes_on() {
        assert_recording_survives(false, |handle| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle.with_source(|_: &mut PanickingThreadHookSource| panic!("from the closure"))
            }));
            let payload = result.expect_err("the caller must see its own panic");
            assert_eq!(payload.downcast_ref(), Some(&"from the closure"));
            assert!(
                handle
                    .with_source(|_: &mut PanickingThreadHookSource| ())
                    .is_some(),
                "the source must stay reachable"
            );
        });
    }

    #[test]
    fn on_thread_start_panic_does_not_stop_recording() {
        assert_recording_survives(true, |handle| {
            let err = handle
                .track_current_thread()
                .expect_err("a source that panicked did not start");
            assert!(err.to_string().contains("panicking_thread_hook"), "{err}");
        });
    }

    #[test]
    fn on_thread_stop_panic_does_not_stop_recording() {
        assert_recording_survives(false, |handle| {
            drop(handle.track_current_thread().expect("track"));
        });
    }
}
