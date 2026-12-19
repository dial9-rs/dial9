//! `ThreadLocalBuffer` is the entrypoint for almost all dial9 events
//!
//! The TL buffer is created lazily the first time an event is sent. Events are encoded directly
//! into a thread-local `Encoder<Vec<u8>>` and flushed to the central collector when the encoded
//! batch reaches the configured batch size (default 1 MB).
//!
//! Each buffer is wrapped in `Arc<Mutex<…>>` so the flush thread can intrusively
//! drain idle/silent threads via `TlBufferHandle`s registered in `SharedState`.
use crate::collector::CentralCollector;
use crate::primitives::sync::atomic::{AtomicU64, Ordering};
use crate::primitives::sync::{Arc, Mutex, Weak};
use ahash::AHashMap;
use dial9_trace_format::encoder::Encoder;
use dial9_trace_format::{InternedStackFrames, InternedString};
use std::cell::Cell;
use std::panic::Location;
use std::time::Duration;

// ── Public API types ────────────────────────────────────────────────────────

/// Scoped encoder for writing events into the thread-local trace buffer.
///
/// Provides access to string interning and event encoding. The borrow lifetime
/// ensures that [`InternedString`] handles created via [`intern_string`](Self::intern_string)
/// are used within the same batch — they become invalid after the buffer flushes.
///
/// You don't construct this directly; it's passed to [`Encodable::encode`].
pub struct ThreadLocalEncoder<'a> {
    encoder: &'a mut Encoder<Vec<u8>>,
    location_cache: &'a mut AHashMap<usize, CachedLocation>,
    batch_generation: u64,
    /// Events written through this handle; feeds the buffer's batch count so
    /// callers that decline to write (e.g. the metrique sink dropping an
    /// entry) are not counted.
    events_written: &'a mut usize,
}

impl std::fmt::Debug for ThreadLocalEncoder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadLocalEncoder").finish_non_exhaustive()
    }
}

impl ThreadLocalEncoder<'_> {
    /// Intern a string into the trace's string pool, returning a compact handle.
    ///
    /// If the string was already interned in this batch, returns the existing handle
    /// (no duplicate wire data). The returned [`InternedString`] is only valid for
    /// encoding within this same [`Encodable::encode`] call.
    pub fn intern_string(&mut self, s: &str) -> InternedString {
        self.encoder.intern_string_infallible(s)
    }

    /// Intern a stack-frame vector into the trace's stack pool, returning a compact handle.
    ///
    /// If the stack was already interned in this batch, returns the existing handle
    /// (no duplicate wire data). The returned [`InternedStackFrames`] is only valid for
    /// encoding within this same [`Encodable::encode`] call.
    pub fn intern_stack_frames(&mut self, frames: &[u64]) -> InternedStackFrames {
        self.encoder.intern_stack_frames_infallible(frames)
    }

    /// Encode a [`TraceEvent`](dial9_trace_format::TraceEvent) struct into the buffer.
    pub fn encode(&mut self, event: &impl dial9_trace_format::TraceEvent) {
        self.encoder.write_infallible(event);
        *self.events_written += 1;
    }

    /// Write an event with a dynamically-registered schema.
    ///
    /// `timestamp_ns` is the event's monotonic clock timestamp.
    /// `values` must match the schema's field definitions in order (excluding the timestamp).
    /// The schema is auto-registered on first use per buffer flush cycle.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use dial9_trace_format::types::FieldValue;
    ///
    /// enc.write_event(&schema, timestamp_ns, &[
    ///     FieldValue::Varint(worker_id),
    ///     FieldValue::PooledString(enc.intern_string("hello")),
    /// ]);
    /// ```
    #[doc(hidden)]
    /// Errors on validation failure; the event is dropped and the calling
    /// thread is never panicked. The caller decides whether and how to
    /// report (it knows the event's provenance; rate-limit in loops).
    #[must_use = "a validation failure means the event was dropped"]
    pub fn write_event(
        &mut self,
        schema: &dial9_trace_format::encoder::Schema,
        timestamp_ns: u64,
        values: &[dial9_trace_format::types::FieldValue],
    ) -> std::io::Result<()> {
        self.encoder.write_event(schema, timestamp_ns, values)?;
        *self.events_written += 1;
        Ok(())
    }

    /// Intern a `&'static Location` (caching its string and current-batch pool ID).
    #[doc(hidden)]
    pub fn intern_location(&mut self, location: &'static Location<'static>) -> InternedString {
        let key = location as *const Location<'static> as usize;
        if let Some(cached) = self.location_cache.get_mut(&key) {
            if cached.batch_generation != self.batch_generation {
                cached.id = self.encoder.intern_string_infallible(&cached.text);
                cached.batch_generation = self.batch_generation;
            }
            return cached.id;
        }

        let text = location.to_string();
        let id = self.encoder.intern_string_infallible(&text);
        self.location_cache.insert(
            key,
            CachedLocation {
                text,
                id,
                batch_generation: self.batch_generation,
            },
        );
        id
    }
}

/// Trait for types that can be encoded into a dial9 trace.
///
/// # Simple case — `#[derive(TraceEvent)]`
///
/// Any type implementing [`TraceEvent`](dial9_trace_format::TraceEvent) automatically
/// implements `Encodable` via a blanket impl, so you can pass it directly to
/// `Dial9Handle::record_event`:
///
/// ```ignore
/// #[derive(TraceEvent)]
/// struct MyEvent {
///     #[traceevent(timestamp)]
///     timestamp_ns: u64,
///     request_count: u32,
/// }
/// handle.record_event(MyEvent { timestamp_ns: now, request_count: 42 });
/// ```
///
/// # Advanced case — string interning
///
/// Implement `Encodable` manually when you need [`InternedString`] fields
/// for efficient repeated-string encoding:
///
/// ```ignore
/// struct HttpRequest { timestamp_ns: u64, method: String, status: u32 }
///
/// impl Encodable for HttpRequest {
///     fn encode(&self, enc: &mut ThreadLocalEncoder<'_>) {
///         let method = enc.intern_string(&self.method);
///         enc.encode(&HttpRequestWire {
///             timestamp_ns: self.timestamp_ns,
///             method,
///             status: self.status,
///         });
///     }
/// }
/// ```
///
/// # Wire event naming
///
/// The event name in the trace comes from the struct passed to
/// [`ThreadLocalEncoder::encode`], not from the type implementing `Encodable`.
/// In the example above, the trace will contain events named `"HttpRequestWire"`,
/// not `"HttpRequest"`.
///
pub trait Encodable {
    /// Encode this event into the thread-local trace buffer.
    ///
    /// Implementations should call [`ThreadLocalEncoder::encode`] exactly once.
    /// Each `encode` call is counted as one event for buffer flush decisions;
    /// calling `encode` multiple times will produce multiple wire events but
    /// only one event will be counted.
    ///
    /// Events recorded on the same thread while `encode` runs are dropped.
    fn encode(&self, encoder: &mut ThreadLocalEncoder<'_>);
}

impl<T: dial9_trace_format::TraceEvent> Encodable for T {
    fn encode(&self, encoder: &mut ThreadLocalEncoder<'_>) {
        encoder.encode(self);
    }
}

// ── Thread-local buffer internals ───────────────────────────────────────────

/// Tracks the last drain epoch at which a particular thread-local buffer
/// was flushed. The flush thread reads this (relaxed) to skip buffers
/// that have self-flushed recently, avoiding contention with busy workers.
#[derive(Clone)]
pub(crate) struct FlushEpoch(Arc<AtomicU64>);

impl FlushEpoch {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    pub(crate) fn store(&self, epoch: u64) {
        self.0.store(epoch, Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Default maximum encoded batch size before flushing (~1MB).
const DEFAULT_BATCH_SIZE: usize = 1023 * 1024;
/// Spare capacity past `batch_size` in every batch buffer. `should_flush` is
/// checked after an event is written, so a full batch overshoots `batch_size`
/// by up to one event; the headroom keeps that last event from regrowing the
/// buffer (and copying the whole batch).
const BATCH_HEADROOM: usize = 1024;

fn batch_buffer(batch_size: usize) -> Vec<u8> {
    Vec::with_capacity(batch_size + BATCH_HEADROOM)
}

struct CachedLocation {
    text: String,
    id: InternedString,
    batch_generation: u64,
}

pub(crate) struct ThreadLocalBuffer {
    encoder: Encoder<Vec<u8>>,
    event_count: usize,
    batch_size: usize,
    collector: Option<Arc<CentralCollector>>,
    /// Caches location strings and their pool IDs for the current batch.
    /// Bounded by the number of `#[track_caller]` call sites in the program,
    /// which is fixed at compile time, so this does not grow unboundedly.
    location_cache: AHashMap<usize, CachedLocation>,
    /// Advances on every encoder reset; `flush_epoch` tracks drain scheduling.
    batch_generation: u64,
    /// Last drain epoch at which this buffer was flushed. Shared with the
    /// flush thread via `TlBufferHandle` so it can skip busy workers.
    pub(crate) flush_epoch: FlushEpoch,
}

impl Default for ThreadLocalBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadLocalBuffer {
    fn new() -> Self {
        Self::with_batch_size(DEFAULT_BATCH_SIZE)
    }

    fn with_batch_size(batch_size: usize) -> Self {
        Self {
            encoder: Encoder::new_to(batch_buffer(batch_size)).expect("Vec::write_all cannot fail"),
            event_count: 0,
            batch_size,
            collector: None,
            location_cache: AHashMap::default(),
            batch_generation: 0,
            flush_epoch: FlushEpoch::new(),
        }
    }

    /// Ensure the collector reference is set. Called on every record_event;
    /// only the first call per thread actually stores the Arc.
    /// Returns `true` on the first call (when the collector was not yet set).
    fn set_collector(&mut self, collector: &Arc<CentralCollector>) -> bool {
        if self.collector.is_none() {
            self.collector = Some(Arc::clone(collector));
            return true;
        }
        false
    }

    fn thread_local_encoder(&mut self) -> ThreadLocalEncoder<'_> {
        ThreadLocalEncoder {
            encoder: &mut self.encoder,
            location_cache: &mut self.location_cache,
            batch_generation: self.batch_generation,
            events_written: &mut self.event_count,
        }
    }

    // Only reached via `encode_single` (test-util) and core's own tests.
    #[cfg_attr(not(feature = "test-util"), allow(dead_code))]
    fn record_encodable(&mut self, event: &dyn Encodable) {
        event.encode(&mut self.thread_local_encoder());
    }

    fn should_flush(&self) -> bool {
        self.encoder.bytes_written() as usize >= self.batch_size
    }

    pub(crate) fn flush(&mut self) -> crate::collector::Batch {
        let event_count = self.event_count as u64;
        let encoded_bytes = self
            .encoder
            .reset_to_infallible(batch_buffer(self.batch_size));
        self.batch_generation = self.batch_generation.wrapping_add(1);
        if self.batch_generation == 0 {
            // Old cached generations could match again after wraparound.
            self.location_cache.clear();
        }
        self.event_count = 0;
        crate::collector::Batch::new(encoded_bytes, event_count)
    }

    pub(crate) fn has_pending_events(&self) -> bool {
        self.event_count > 0
    }
}

crate::test_util_pub! {
/// Encode a single event into a self-contained batch (header + event).
fn encode_single(event: &dyn Encodable) -> Vec<u8> {
    let mut buf = ThreadLocalBuffer::with_batch_size(1024);
    buf.record_encodable(event);
    buf.flush().into_encoded_bytes()
}
}

impl Drop for ThreadLocalBuffer {
    fn drop(&mut self) {
        if self.event_count > 0 {
            if let Some(collector) = self.collector.take() {
                collector.accept_flush(self.flush());
            } else {
                crate::rate_limit::rate_limited!(Duration::from_secs(60), {
                    tracing::warn!(
                        "dial9-tokio-telemetry: dropping {} unflushed events (no collector registered on this thread)",
                        self.event_count
                    );
                });
            }
        }
    }
}

/// A handle to a thread-local buffer, held by `SharedState` so the flush
/// thread can intrusively drain idle/silent buffers.
pub(crate) struct TlBufferHandle {
    pub(crate) buffer: Weak<Mutex<ThreadLocalBuffer>>,
    pub(crate) flush_epoch: FlushEpoch,
}

/// The current thread's buffer.
struct TlBuffer {
    buffer: Arc<Mutex<ThreadLocalBuffer>>,
    /// Set while this thread holds `buffer`'s lock in [`with_encoder`].
    locked: Cell<bool>,
}

/// Clears [`TlBuffer::locked`] when dropped, including on unwind.
struct UnlockOnDrop<'a>(&'a Cell<bool>);

impl Drop for UnlockOnDrop<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

crate::primitives::thread_local! {
    static BUFFER: TlBuffer = TlBuffer {
        buffer: Arc::new(Mutex::new(ThreadLocalBuffer::new())),
        locked: Cell::new(false),
    };
}

/// Drain the current thread's buffer into `collector`, even if not full.
/// Used at shutdown and before flush cycles to avoid losing events.
pub(crate) fn drain_to_collector(collector: &CentralCollector) {
    let drained = BUFFER.try_with(|tl| {
        let mut buf = match tl.buffer.lock() {
            Ok(guard) => guard,
            Err(_) => {
                crate::rate_limit::rate_limited!(Duration::from_secs(60), {
                    tracing::error!("dial9: thread-local buffer mutex poisoned in drain_to_collector; skipping drain");
                });
                return;
            }
        };
        if buf.event_count > 0 {
            collector.accept_flush(buf.flush());
        }
    });
    if drained.is_err() {
        // Destroyed during thread teardown; its `Drop` already flushed it.
        crate::rate_limit::rate_limited!(Duration::from_secs(60), {
            tracing::debug!("dial9: thread-local buffer already destroyed; skipping drain");
        });
    }
}

pub(crate) fn record_encodable_event(
    event: &dyn Encodable,
    collector: &Arc<CentralCollector>,
    drain_epoch: &AtomicU64,
) -> Option<TlBufferHandle> {
    with_encoder(|enc| event.encode(enc), collector, drain_epoch)
}

pub(crate) fn with_encoder(
    f: impl FnOnce(&mut ThreadLocalEncoder<'_>),
    collector: &Arc<CentralCollector>,
    drain_epoch: &AtomicU64,
) -> Option<TlBufferHandle> {
    // `try_with`: a TLS destructor that runs after `BUFFER`'s
    // can still record. `with` would panic, and a panic
    // escaping a TLS destructor aborts the process.
    let result = BUFFER.try_with(|tl| {
        // `f` can record on this thread again (an `encode` that records, or
        // an instrumented call the tracing layer sees). Locking again would
        // deadlock.
        if tl.locked.replace(true) {
            crate::rate_limit::rate_limited!(Duration::from_secs(60), {
                tracing::warn!(
                    "dial9: event recorded while this thread was encoding another event; dropping it"
                );
            });
            return None;
        }
        let _unlock = UnlockOnDrop(&tl.locked);
        let mut buf = match tl.buffer.lock() {
            Ok(guard) => guard,
            Err(_) => {
                crate::rate_limit::rate_limited!(Duration::from_secs(60), {
                    tracing::error!("dial9: thread-local buffer mutex poisoned in with_encoder; dropping events for this thread");
                });
                return None;
            }
        };
        let first_call = buf.set_collector(collector);
        f(&mut buf.thread_local_encoder());
        let current_epoch = drain_epoch.load(Ordering::Relaxed);
        if buf.should_flush() || buf.flush_epoch.load() < current_epoch {
            collector.accept_flush(buf.flush());
            buf.flush_epoch.store(current_epoch);
        }
        if first_call {
            Some(TlBufferHandle {
                buffer: Arc::downgrade(&tl.buffer),
                flush_epoch: buf.flush_epoch.clone(),
            })
        } else {
            None
        }
    });
    match result {
        Ok(handle) => handle,
        Err(_) => {
            crate::rate_limit::rate_limited!(Duration::from_secs(60), {
                tracing::warn!(
                    "dial9: event recorded during thread teardown after the thread-local buffer was destroyed; dropping it"
                );
            });
            None
        }
    }
}

/// Runs `setup` then exits a fresh thread, with `on_teardown` running from a
/// thread-local destructor after those of any dial9 thread-locals `setup`
/// touched (destructors run in reverse registration order).
#[cfg(all(test, not(shuttle)))]
pub(crate) fn run_after_tls_teardown(
    setup: impl FnOnce() + Send + 'static,
    on_teardown: impl FnOnce() + Send + 'static,
) {
    struct OnDrop(Option<Box<dyn FnOnce()>>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    std::thread_local! {
        static LATE: std::cell::RefCell<OnDrop> = const { std::cell::RefCell::new(OnDrop(None)) };
    }
    std::thread::spawn(move || {
        LATE.with(|late| late.borrow_mut().0 = Some(Box::new(on_teardown)));
        setup();
    })
    .join()
    .expect("thread with late TLS destructor exits cleanly");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> crate::format::ClockSyncEvent {
        crate::format::ClockSyncEvent {
            timestamp_ns: 1000,
            realtime_ns: 2000,
        }
    }

    #[derive(dial9_trace_format::TraceEvent)]
    struct BorrowedEvent<'a> {
        #[traceevent(timestamp)]
        timestamp_ns: u64,
        value: &'a str,
    }

    #[test]
    fn test_buffer_creation() {
        let buffer = ThreadLocalBuffer::new();
        assert_eq!(buffer.event_count, 0);
        assert_eq!(buffer.batch_size, DEFAULT_BATCH_SIZE);
    }

    #[test]
    fn test_record_event() {
        let mut buffer = ThreadLocalBuffer::new();
        buffer.record_encodable(&sample_event());
        assert_eq!(buffer.event_count, 1);
        assert!(buffer.encoder.bytes_written() > 0);
    }

    #[test]
    fn borrowed_trace_event_is_encodable() {
        let value = String::from("borrowed");
        let event = BorrowedEvent {
            timestamp_ns: 1000,
            value: &value,
        };
        let mut buffer = ThreadLocalBuffer::new();
        buffer.record_encodable(&event);
        assert_eq!(buffer.event_count, 1);
        assert!(buffer.encoder.bytes_written() > 0);
    }

    #[test]
    fn test_should_flush_respects_batch_size() {
        // Use a threshold above the five-byte header so one event triggers flush.
        let mut buffer = ThreadLocalBuffer::with_batch_size(6);
        assert!(!buffer.should_flush());
        buffer.record_encodable(&sample_event());
        assert!(buffer.should_flush());
    }

    #[test]
    fn test_should_flush_default_batch_size() {
        let mut buffer = ThreadLocalBuffer::new();
        assert!(!buffer.should_flush());
        buffer.record_encodable(&sample_event());
        // A single small event should not exceed 1 MB.
        assert!(!buffer.should_flush());
    }

    #[test]
    fn test_flush() {
        let mut buffer = ThreadLocalBuffer::new();
        buffer.record_encodable(&sample_event());
        let batch = buffer.flush();
        assert!(!batch.encoded_bytes().is_empty());
        assert_eq!(buffer.event_count, 0);
    }

    #[test]
    fn test_flush_epoch_store_load() {
        let epoch = FlushEpoch::new();
        assert_eq!(epoch.load(), 0);
        epoch.store(42);
        assert_eq!(epoch.load(), 42);
    }

    #[test]
    fn test_flush_epoch_shared_across_threads() {
        let epoch = FlushEpoch::new();
        let epoch_clone = epoch.clone();
        let handle = std::thread::spawn(move || {
            epoch_clone.store(7);
        });
        handle.join().unwrap();
        assert_eq!(epoch.load(), 7);
    }

    #[test]
    fn test_flush_epoch_stamped_on_self_flush() {
        let collector = Arc::new(CentralCollector::new());
        let drain_epoch = AtomicU64::new(5);
        // Use a tiny batch size so a single event triggers self-flush.
        // We can't use record_event (thread-local) easily, so test the
        // logic directly: flush + stamp.
        let mut buffer = ThreadLocalBuffer::with_batch_size(1);
        buffer.set_collector(&collector);
        buffer.record_encodable(&sample_event());
        assert!(buffer.should_flush());
        buffer
            .flush_epoch
            .store(drain_epoch.load(Ordering::Relaxed));
        collector.accept_flush(buffer.flush());
        assert_eq!(buffer.flush_epoch.load(), 5);
    }

    /// A late TLS destructor recording after `BUFFER` is destroyed drops the
    /// event instead of aborting the process.
    #[cfg(not(shuttle))]
    #[test]
    fn record_after_buffer_destroyed_is_dropped() {
        let collector = Arc::new(CentralCollector::new());
        let drain_epoch = Arc::new(AtomicU64::new(0));
        let (c1, e1) = (collector.clone(), drain_epoch.clone());
        let (c2, e2) = (collector.clone(), drain_epoch.clone());
        run_after_tls_teardown(
            move || {
                record_encodable_event(&sample_event(), &c1, &e1);
            },
            move || {
                assert!(record_encodable_event(&sample_event(), &c2, &e2).is_none());
                drain_to_collector(&c2);
            },
        );
        // Only the setup event, flushed by `BUFFER`'s destructor.
        let batch = collector.next().expect("setup event flushed on teardown");
        assert_eq!(batch.event_count(), 1);
        assert!(collector.next().is_none());
    }

    /// A record made while this thread's buffer is locked (from inside an
    /// `encode` or a `with_encoder` closure) is dropped instead of
    /// deadlocking, and the thread keeps recording afterwards.
    #[cfg(not(shuttle))]
    #[test]
    fn record_while_encoding_is_dropped() {
        /// Records through both entry points while it is being encoded, then
        /// writes its own event.
        struct RecordsWhileEncoding {
            collector: Arc<CentralCollector>,
            drain_epoch: Arc<AtomicU64>,
        }

        impl Encodable for RecordsWhileEncoding {
            fn encode(&self, enc: &mut ThreadLocalEncoder<'_>) {
                let (collector, epoch) = (&self.collector, &self.drain_epoch);
                record_encodable_event(&sample_event(), collector, epoch);
                record_encodable_event(&sample_event(), collector, epoch);
                with_encoder(
                    |enc| {
                        enc.encode(&BorrowedEvent {
                            timestamp_ns: 1000,
                            value: "nested",
                        })
                    },
                    collector,
                    epoch,
                );
                enc.encode(&BorrowedEvent {
                    timestamp_ns: 1000,
                    value: "outer",
                });
            }
        }

        let collector = Arc::new(CentralCollector::new());
        let drain_epoch = Arc::new(AtomicU64::new(0));
        let (c, e) = (collector.clone(), drain_epoch.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let outer = RecordsWhileEncoding {
                collector: c.clone(),
                drain_epoch: e.clone(),
            };
            record_encodable_event(&outer, &c, &e);
            with_encoder(
                |enc| {
                    outer.encode(enc);
                    enc.encode(&sample_event());
                },
                &c,
                &e,
            );
            record_encodable_event(&sample_event(), &c, &e);
            drain_to_collector(&c);
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "recording from inside an encode deadlocked the thread"
        );
        thread.join().unwrap();

        let mut events = 0;
        while let Some(batch) = collector.next() {
            events += batch.event_count();
        }
        // Both `outer` events and both `sample_event`s; none of the nested records.
        assert_eq!(events, 4);
    }

    #[test]
    fn test_mutex_accessible_from_another_thread() {
        let buf = Arc::new(Mutex::new(ThreadLocalBuffer::new()));
        let buf_clone = Arc::clone(&buf);
        // Write an event from a different thread.
        let handle = std::thread::spawn(move || {
            let mut guard = buf_clone.lock().unwrap();
            guard.record_encodable(&sample_event());
            assert_eq!(guard.event_count, 1);
        });
        handle.join().unwrap();
        // Main thread can also access it.
        let guard = buf.lock().unwrap();
        assert_eq!(guard.event_count, 1);
    }

    #[test]
    fn location_ids_are_refreshed_after_flush() {
        use dial9_trace_format::decoder::Decoder;

        let first = Location::caller();
        let second = Location::caller();
        let mut buffer = ThreadLocalBuffer::with_batch_size(1024);

        for locations in [[first, second], [second, first]] {
            let ids = {
                let mut encoder = buffer.thread_local_encoder();
                [
                    encoder.intern_location(locations[0]),
                    encoder.intern_location(locations[1]),
                ]
            };
            let bytes = buffer.flush().into_encoded_bytes();
            let mut decoder = Decoder::new(&bytes).unwrap();
            decoder.decode_all();
            for (&location, &id) in locations.iter().zip(ids.iter()) {
                assert_eq!(
                    decoder.string_pool().get(id),
                    Some(location.to_string().as_str())
                );
            }
        }
    }

    /// Fill a buffer the way a busy worker does: record until `should_flush`,
    /// then flush. Returns the capacity of each flushed batch.
    fn full_batch_capacities(buffer: &mut ThreadLocalBuffer, batches: usize) -> Vec<usize> {
        (0..batches)
            .map(|_| {
                while !buffer.should_flush() {
                    buffer.record_encodable(&sample_event());
                }
                buffer.flush().into_encoded_bytes().capacity()
            })
            .collect()
    }

    #[test]
    fn full_batches_fit_without_regrowing() {
        let batch_size = 4096;
        let mut buffer = ThreadLocalBuffer::with_batch_size(batch_size);
        for capacity in full_batch_capacities(&mut buffer, 3) {
            assert_eq!(capacity, batch_size + BATCH_HEADROOM);
        }
    }

    /// Run with `cargo test --release -p dial9-core --lib bench_full_batch_cycle -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_full_batch_cycle() {
        use std::hint::black_box;
        use std::time::Instant;

        const BATCHES: usize = 200;
        let mut buffer = ThreadLocalBuffer::new();
        // Warm up: the first batch uses the constructor's allocation.
        full_batch_capacities(&mut buffer, 1);
        let start = Instant::now();
        let mut events = 0usize;
        let mut capacity = 0usize;
        for _ in 0..BATCHES {
            while !buffer.should_flush() {
                buffer.record_encodable(black_box(&sample_event()));
                events += 1;
            }
            let bytes = buffer.flush().into_encoded_bytes();
            capacity = bytes.capacity();
            black_box(bytes);
        }
        let elapsed = start.elapsed();
        println!(
            "full_batch_cycle: {:.2} ns/event, {:.1} us/batch, flushed batch capacity {capacity} B ({events} events, {BATCHES} batches, {elapsed:?})",
            elapsed.as_nanos() as f64 / events as f64,
            elapsed.as_nanos() as f64 / 1000.0 / BATCHES as f64,
        );
    }

    /// Run with `cargo test --release -p dial9-core --lib bench_location_intern -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_location_intern() {
        use std::hint::black_box;
        use std::time::Instant;

        let location = Location::caller();
        let mut buffer = ThreadLocalBuffer::with_batch_size(1024);
        const BATCHES: usize = 20;
        const CALLS_PER_BATCH: usize = 50_000;
        let start = Instant::now();
        for _ in 0..BATCHES {
            {
                let mut encoder = buffer.thread_local_encoder();
                for _ in 0..CALLS_PER_BATCH {
                    black_box(encoder.intern_location(black_box(location)));
                }
            }
            black_box(buffer.flush());
        }
        let elapsed = start.elapsed();
        println!(
            "intern_location: {:.2} ns/call ({elapsed:?} for {} calls)",
            elapsed.as_nanos() as f64 / (BATCHES * CALLS_PER_BATCH) as f64,
            BATCHES * CALLS_PER_BATCH
        );
    }
}
