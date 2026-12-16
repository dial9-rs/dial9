//! User-provided custom event callbacks.

use crate::clock::clock_monotonic_ns;
use crate::encoder::Encodable;
use crate::source::{FlushContext, Source};
use std::time::{Duration, Instant};

/// Configuration for custom event callbacks.
///
/// Build via `CustomEventsConfig::builder()...build()`, then plug the
/// [`CustomEventsSource`] into a recorder.
#[derive(Debug, Clone, bon::Builder)]
pub struct CustomEventsConfig {
    /// Minimum time between callback invocations.
    ///
    /// Defaults to [`Duration::ZERO`], which runs the callback during every
    /// flush cycle while telemetry is enabled.
    #[builder(default)]
    minimum_interval: Duration,
}

impl Default for CustomEventsConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl CustomEventsConfig {
    /// Minimum time between callback invocations.
    ///
    /// [`Duration::ZERO`] means the callback runs during every flush cycle
    /// while telemetry is enabled.
    pub fn minimum_interval(&self) -> Duration {
        self.minimum_interval
    }
}

/// Context passed to a custom event callback.
///
/// Use [`record_event`](Self::record_event) to emit user-defined
/// [`Encodable`] events into the trace.
pub struct CustomEventsContext<'a> {
    flush_ctx: &'a FlushContext<'a>,
    timestamp_ns: u64,
}

impl std::fmt::Debug for CustomEventsContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomEventsContext")
            .field("timestamp_ns", &self.timestamp_ns)
            .finish_non_exhaustive()
    }
}

impl CustomEventsContext<'_> {
    /// Monotonic timestamp captured for this callback invocation.
    pub fn timestamp_ns(&self) -> u64 {
        self.timestamp_ns
    }

    /// Record a user-defined event into the trace.
    pub fn record_event(&mut self, event: impl Encodable) {
        self.flush_ctx.record_event(&event);
    }
}

type CustomEventsCallback = Box<dyn for<'a> FnMut(&mut CustomEventsContext<'a>) + Send + 'static>;

/// Flush-thread source that runs a user callback each cycle to record custom events.
pub struct CustomEventsSource {
    config: CustomEventsConfig,
    callback: CustomEventsCallback,
    last_run: Option<Instant>,
    /// Set by the recording hooks; while set, `flush` takes no sample.
    paused: bool,
}

impl std::fmt::Debug for CustomEventsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomEventsSource")
            .field("config", &self.config)
            .field("last_run", &self.last_run)
            .finish_non_exhaustive()
    }
}

impl CustomEventsSource {
    /// Build a source that invokes `callback` at the config's interval.
    pub fn new<F>(config: CustomEventsConfig, callback: F) -> Self
    where
        F: for<'a> FnMut(&mut CustomEventsContext<'a>) + Send + 'static,
    {
        Self {
            config,
            callback: Box::new(callback),
            last_run: None,
            paused: false,
        }
    }
}

impl Source for CustomEventsSource {
    fn flush(&mut self, ctx: &FlushContext<'_>) {
        // Samples when flushed, so takes nothing while paused: the shutdown
        // cycle flushes a paused recorder's sources too.
        if self.paused {
            return;
        }
        let now = Instant::now();
        if let Some(last_run) = self.last_run
            && now.duration_since(last_run) < self.config.minimum_interval
        {
            return;
        }
        self.last_run = Some(now);

        let mut custom_ctx = CustomEventsContext {
            flush_ctx: ctx,
            timestamp_ns: clock_monotonic_ns(),
        };
        (self.callback)(&mut custom_ctx);
    }

    fn name(&self) -> &'static str {
        "custom_events"
    }

    fn on_recording_disabled(&mut self) {
        self.paused = true;
    }

    fn on_recording_enabled(&mut self) {
        self.paused = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_state::SharedState;
    use dial9_trace_format::TraceEvent;
    use dial9_trace_format::decoder::Decoder;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, serde::Deserialize, TraceEvent)]
    struct TestEvent {
        #[traceevent(timestamp)]
        timestamp_ns: u64,
        value: u64,
    }

    /// Drain everything recorded in `shared` into raw encoded-segment bytes.
    fn drain_encoded(shared: &SharedState) -> Vec<Vec<u8>> {
        crate::encoder::drain_to_collector(&shared.collector);
        let mut out = Vec::new();
        while let Some(batch) = shared.collector.next() {
            out.push(batch.into_encoded_bytes());
        }
        out
    }

    fn decode_test_events(bytes: &[u8]) -> Vec<TestEvent> {
        let mut decoder = Decoder::new(bytes).expect("batch should contain a valid trace");
        let mut events = Vec::new();
        decoder
            .for_each_event(|raw| {
                if raw.name == "TestEvent" {
                    events.push(raw.deserialize().expect("test event should decode"));
                }
            })
            .expect("decode batch");
        events
    }

    #[test]
    fn default_minimum_interval_runs_every_flush_cycle() {
        assert_eq!(
            CustomEventsConfig::default().minimum_interval(),
            Duration::ZERO
        );
    }

    #[test]
    fn source_records_callback_events() {
        let shared = SharedState::new(0);
        let ctx = shared.flush_context();
        let mut source = CustomEventsSource::new(CustomEventsConfig::default(), |ctx| {
            ctx.record_event(TestEvent {
                timestamp_ns: ctx.timestamp_ns(),
                value: 42,
            });
        });

        source.flush(&ctx);
        let events: Vec<_> = drain_encoded(&shared)
            .iter()
            .flat_map(|b| decode_test_events(b))
            .collect();

        assert_eq!(events.len(), 1);
        assert!(events[0].timestamp_ns > 0);
        assert_eq!(events[0].value, 42);
    }

    #[test]
    fn source_respects_minimum_interval() {
        let shared = SharedState::new(0);
        let ctx = shared.flush_context();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let config = CustomEventsConfig::builder()
            .minimum_interval(Duration::from_secs(60))
            .build();
        let mut source = CustomEventsSource::new(config, move |_ctx| {
            callback_calls.fetch_add(1, Ordering::Relaxed);
        });

        source.flush(&ctx);
        source.flush(&ctx);

        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn zero_minimum_interval_does_not_throttle() {
        let shared = SharedState::new(0);
        let ctx = shared.flush_context();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let mut source = CustomEventsSource::new(CustomEventsConfig::default(), move |_ctx| {
            callback_calls.fetch_add(1, Ordering::Relaxed);
        });

        source.flush(&ctx);
        source.flush(&ctx);

        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    /// The callback is a fresh reading, not buffered data, so a paused source
    /// must not run it; resuming must run it again.
    #[test]
    fn source_skips_callback_while_paused() {
        let shared = SharedState::new(0);
        let ctx = shared.flush_context();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let mut source = CustomEventsSource::new(CustomEventsConfig::default(), move |_ctx| {
            callback_calls.fetch_add(1, Ordering::Relaxed);
        });

        source.on_recording_disabled();
        source.flush(&ctx);
        let while_paused = calls.load(Ordering::Relaxed);
        source.on_recording_enabled();
        source.flush(&ctx);

        assert_eq!(
            (while_paused, calls.load(Ordering::Relaxed)),
            (0, 1),
            "(callback runs while paused, callback runs after resume)"
        );
    }

    /// Shutdown flushes a paused recorder's sources to drain what they
    /// buffered; that must not run the callback of a recorder that never
    /// recorded.
    #[test]
    fn paused_recorder_shutdown_does_not_run_the_callback() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let callback_calls = calls.clone();
        let recorder =
            crate::recorder::recorder(crate::buffer::MemoryBuffer::new(1 << 20).expect("writer"))
                .with_custom_events(CustomEventsConfig::default(), move |_ctx| {
                    callback_calls.fetch_add(1, Ordering::Relaxed);
                })
                .paused()
                .build();

        recorder.graceful_shutdown(Duration::ZERO);

        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
}
