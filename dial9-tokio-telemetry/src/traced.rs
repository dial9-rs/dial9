//! Future wrappers for task instrumentation.

use crate::rate_limit::rate_limited;
use crate::telemetry::format::WakeEventEvent;
use crate::telemetry::recorder::RuntimeContext;
use crate::telemetry::task_metadata::TaskId;
use dial9_core::handle::Dial9Handle;
use futures_util::task::{ArcWake, AtomicWaker, waker as arc_waker};
use pin_project_lite::pin_project;
use std::future::Future;
use std::panic::Location;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

pin_project! {
    /// Future wrapper produced by `spawn_with` for custom spawn APIs.
    ///
    /// On first poll, `TracedFuture<F>` resolves the surrounding Tokio task ID
    /// and uses it for task instrumentation. If the future is polled outside a
    /// Tokio task context, it runs as a transparent passthrough without wake
    /// tracking or task dumps.
    pub struct TracedFuture<F> {
        // Never moves once the task is pinned: instrumentation is set up next
        // to it on first poll instead of by wrapping it, which would copy the
        // whole future out of the task and back.
        #[pin]
        inner: F,
        state: TracedState,
        // Carried to the first poll, where the task id becomes resolvable.
        spawn_loc: &'static Location<'static>,
    }
}

impl<F> std::fmt::Debug for TracedFuture<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TracedFuture").finish_non_exhaustive()
    }
}

/// How a [`TracedFuture`] obtains its recording handle at first poll.
enum HandleSource {
    /// Instrument with this handle when a Tokio task context is present.
    /// Captured eagerly at spawn time on the spawning thread.
    Eager(Dial9Handle),
    /// Never instrument, run as a transparent passthrough.
    Passthrough,
    /// Resolve the handle from the polling thread's current dial9 runtime at
    /// first poll. Used by [`spawn_in`](crate::telemetry::spawn_in), which
    /// spawns from an arbitrary thread where the target runtime's handle is not
    /// yet reachable; the first poll runs on that runtime's worker, where the
    /// thread-local handle is set.
    Lazy,
}

impl<F> TracedFuture<F> {
    #[track_caller]
    pub(crate) fn new(inner: F, handle: Option<Dial9Handle>) -> Self {
        let source = match handle {
            Some(handle) => HandleSource::Eager(handle),
            None => HandleSource::Passthrough,
        };
        Self {
            inner,
            state: TracedState::Init(source),
            // The spawn site, resolved through the `#[track_caller]` chain from
            // the public spawn helpers. Stands in for `TaskMeta::spawned_at()`.
            spawn_loc: Location::caller(),
        }
    }

    /// Defer handle resolution to the first poll (see [`HandleSource::Lazy`]).
    #[track_caller]
    pub(crate) fn new_lazy(inner: F) -> Self {
        Self {
            inner,
            state: TracedState::Init(HandleSource::Lazy),
            spawn_loc: Location::caller(),
        }
    }
}

/// Instrumentation of a [`TracedFuture`], kept beside its future.
#[allow(
    clippy::large_enum_variant,
    reason = "lives inside the task allocation; boxing the variant would add an allocation per task"
)]
enum TracedState {
    /// Not polled yet.
    Init(HandleSource),
    /// Polls the future directly, without instrumentation.
    Passthrough,
    Instrumented(Instrumentation),
}

impl TracedState {
    /// Decides on first poll whether and how to instrument. Independent of the
    /// future's type, so it is compiled once rather than per spawned future.
    fn resolve(source: HandleSource) -> Self {
        // Resolve the recording handle. `Lazy` reads the polling thread's
        // current dial9 runtime (set on the worker's thread-local), so a task
        // spawned from off-runtime via `spawn_in` still instruments here.
        let handle = match source {
            HandleSource::Eager(handle) => Some(handle),
            HandleSource::Passthrough => None,
            HandleSource::Lazy => crate::telemetry::recorder::traced_runtime_handle(),
        };
        let Some(handle) = handle else {
            return Self::Passthrough;
        };
        let Some(task_id) = tokio::task::try_id().map(TaskId::from) else {
            rate_limited!(Duration::from_secs(60), {
                tracing::warn!(
                    "Traced future polled outside a Tokio task context; running future without instrumentation"
                );
            });
            return Self::Passthrough;
        };
        Self::Instrumented(Instrumentation {
            #[cfg(feature = "taskdump")]
            task_dump: crate::task_dumped::TaskDumpState::new(handle.clone(), task_id),
            wake: WakeTracer::new(handle, task_id),
        })
    }
}

/// Wake tracking and, with the `taskdump` feature, task dumps for one task.
struct Instrumentation {
    wake: WakeTracer,
    #[cfg(feature = "taskdump")]
    task_dump: crate::task_dumped::TaskDumpState,
}

impl Instrumentation {
    fn poll<F: Future>(
        &mut self,
        inner: Pin<&mut F>,
        cx: &mut Context<'_>,
        spawn_loc: &'static Location<'static>,
    ) -> Poll<F::Output> {
        #[cfg(feature = "taskdump")]
        let task_dump = &mut self.task_dump;
        self.wake.poll(cx, spawn_loc, |cx| {
            #[cfg(feature = "taskdump")]
            return task_dump.poll(inner, cx);
            #[cfg(not(feature = "taskdump"))]
            return inner.poll(cx);
        })
    }
}

/// Captures wake events for a known Tokio task.
struct WakeTracer {
    waker_data: Arc<TracedWakerData>, // reused across polls to avoid a per-poll Arc allocation
    // The runtime this task runs on, when dial9 is attached to it. `None`
    // means nothing to attribute polls to, so this tracer records none.
    runtime_ctx: Option<Arc<RuntimeContext>>,
}

impl WakeTracer {
    fn new(handle: Dial9Handle, task_id: TaskId) -> Self {
        // Tokio's poll hooks cover every poll under the flag, so the tracer
        // never records and has nothing to resolve.
        #[cfg(tokio_unstable)]
        let runtime_ctx = None;
        #[cfg(not(tokio_unstable))]
        let runtime_ctx = crate::telemetry::recorder::current_runtime_ctx(&handle);
        let waker_data = Arc::new(TracedWakerData {
            inner: AtomicWaker::new(),
            woken_task_id: task_id,
            handle,
        });
        Self {
            waker_data,
            runtime_ctx,
        }
    }
}

// --- Waker wrapping ---

/// Shared state threaded through our custom `Waker`.
///
/// `inner` is an `AtomicWaker` so that the waker registered by the executor
/// can be stored and replaced in a thread-safe way without allocating a new
/// `Arc` on every `poll`.
struct TracedWakerData {
    inner: AtomicWaker,
    woken_task_id: TaskId,
    handle: Dial9Handle,
}

impl ArcWake for TracedWakerData {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        record_wake_event(arc_self);
        arc_self.inner.wake();
    }
}

fn record_wake_event(data: &TracedWakerData) {
    data.handle.record_event_with(|| {
        // The worker issuing the wake — not the worker that will execute the woken task
        // (which is unknowable at wake time). Stored in the event as `target_worker`.
        let waking_worker_id = crate::telemetry::recorder::current_worker_id();
        // TODO: cleanly handle more than 255 global workers in the wake event wire format.
        // Wake event wire format uses u8; clamp large worker IDs to UNKNOWN (255).
        let waking_worker_u8 = if waking_worker_id.as_u64() <= 254 {
            waking_worker_id.as_u64() as u8
        } else {
            255
        };
        let waker_task_id = tokio::task::try_id().map(TaskId::from).unwrap_or_default();
        WakeEventEvent {
            timestamp_ns: crate::telemetry::events::clock_monotonic_ns(),
            waker_task_id,
            woken_task_id: data.woken_task_id,
            target_worker: waking_worker_u8,
        }
    });
}

fn make_traced_waker(data: Arc<TracedWakerData>) -> Waker {
    arc_waker(data)
}

impl<F: Future> Future for TracedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if let TracedState::Init(source) = this.state {
            let source = std::mem::replace(source, HandleSource::Passthrough);
            *this.state = TracedState::resolve(source);
        }
        match this.state {
            TracedState::Passthrough => this.inner.poll(cx),
            TracedState::Instrumented(instrumentation) => {
                instrumentation.poll(this.inner, cx, this.spawn_loc)
            }
            TracedState::Init(_) => unreachable!("resolved above"),
        }
    }
}

impl WakeTracer {
    /// Runs `poll_inner` with a context whose waker records wake events, and
    /// records the poll itself when dial9 owns poll events for this runtime.
    fn poll<T>(
        &self,
        cx: &mut Context<'_>,
        spawn_loc: &'static Location<'static>,
        poll_inner: impl FnOnce(&mut Context<'_>) -> Poll<T>,
    ) -> Poll<T> {
        if !self.waker_data.handle.is_enabled() {
            return poll_inner(cx);
        }

        // Store (or replace) the executor's waker so that when our custom
        // waker fires it can forward the notification to the correct waker,
        // even if the task has been moved to a different executor thread
        // between polls.
        self.waker_data.inner.register(cx.waker());

        let traced_waker = make_traced_waker(self.waker_data.clone());
        let mut traced_cx = Context::from_waker(&traced_waker);

        // Only record polls this tracer owns: a task on a runtime dial9 is not
        // attached to has nothing to attribute them to, and poll events claim
        // worker occupancy, so emitting inside an open span (tokio's hooks, or
        // an outer wrapper) would claim the same time twice.
        let Some(ctx) = self
            .runtime_ctx
            .as_deref()
            .filter(|_| !crate::telemetry::recorder::poll_span_open())
        else {
            return poll_inner(&mut traced_cx);
        };
        // Closes the span on the way out, panic or not. A panicking future
        // unwinds past the rest of this function and tokio catches it above us.
        let _guard = PollSpanGuard { ctx };
        ctx.record_poll_start(spawn_loc, self.waker_data.woken_task_id, None);
        poll_inner(&mut traced_cx)
    }
}

/// Closes the poll span its tracer opened. `record_poll_end` clears the
/// thread's span marker unconditionally: a buffer disabled at drop time must
/// not leave the marker set.
struct PollSpanGuard<'a> {
    ctx: &'a RuntimeContext,
}

impl Drop for PollSpanGuard<'_> {
    fn drop(&mut self) {
        self.ctx.record_poll_end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::analysis_events::Dial9Event;
    use crate::telemetry::buffer::{DiskBuffer, MemoryBuffer};
    use crate::telemetry::recorder::{Dial9HandleTokioExt, Dial9TokioHandle, TokioAttachOptions};
    use crate::telemetry::task_metadata::UNKNOWN_TASK_ID;
    use dial9_core::recorder::recorder;
    use dial9_core::test_util;
    use futures_util::task::noop_waker;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::Context;
    use tempfile::TempDir;

    /// Bytes `TracedFuture` adds to the future it wraps. Every spawned task
    /// carries them, and the future never moves past them, so growth here is
    /// a per-task cost worth noticing.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn traced_future_overhead_does_not_grow() {
        async fn holds<const N: usize>() {
            let buf = std::hint::black_box([0u8; N]);
            tokio::task::yield_now().await;
            std::hint::black_box(&buf);
        }
        fn overhead<F>(_: F) -> usize {
            std::mem::size_of::<TracedFuture<F>>() - std::mem::size_of::<F>()
        }
        let expected = if cfg!(feature = "taskdump") { 288 } else { 32 };
        assert_eq!(overhead(holds::<64>()), expected);
        assert_eq!(overhead(holds::<4096>()), expected);
        assert_eq!(overhead(std::future::ready(0u64)), expected);
    }

    #[test]
    fn traced_future_falls_back_after_missing_task_context() {
        let rec = recorder(MemoryBuffer::new(16 * 1024 * 1024).unwrap()).build();
        let handle = rec.handle().clone();

        let mut future = TracedFuture::new(std::future::pending::<()>(), Some(handle));
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(Pin::new(&mut future).poll(&mut cx).is_pending());
        assert!(matches!(future.state, TracedState::Passthrough));

        // This is important to ensure the missing-task fallback is one-way:
        // after the first failed task-id lookup, later polls go straight
        // through without retrying `try_id()` or warning again.
        assert!(Pin::new(&mut future).poll(&mut cx).is_pending());
        assert!(matches!(future.state, TracedState::Passthrough));
    }

    /// Verify that the wake-tracking wrapper records a `WakeEvent` whose `woken_task_id`
    /// matches the spawned task when a `Notify` wakes it.
    ///
    /// This is an integration test: events are written to a real file via
    /// `DiskBuffer` and then read back with `TraceReader`.
    #[test]
    #[cfg(feature = "analysis")]
    fn traced_emits_wake_events() {
        use crate::telemetry::analysis::TraceReader;
        let dir = TempDir::new().unwrap();
        let trace_path = dir.path().join("trace.bin");

        // Build a current-thread runtime so that all tasks — and all thread-local
        // BUFFER accesses — share a single thread with the test itself.
        let rec = recorder(DiskBuffer::single_file(&trace_path).unwrap()).build();
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all();
        let runtime = rec
            .handle()
            .attach_tokio_runtime(builder, TokioAttachOptions::default())
            .unwrap();
        let handle =
            Dial9TokioHandle::for_runtime(runtime.handle().clone(), Some(rec.handle().clone()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let notify_clone = notify.clone();

        // We'll capture the spawned task's ID from inside the task so we can
        // assert the correct `woken_task_id` appears in the recorded events.
        let spawned_id: Arc<Mutex<TaskId>> = Arc::new(Mutex::new(UNKNOWN_TASK_ID));
        let spawned_id_write = spawned_id.clone();

        runtime.block_on(async {
            // Spawn a traced task that blocks on a Notify.
            let join = handle.spawn(async move {
                *spawned_id_write.lock().unwrap() = tokio::task::try_id()
                    .map(TaskId::from)
                    .unwrap_or(UNKNOWN_TASK_ID);
                notify_clone.notified().await;
            });

            // Yield so the spawned task runs its first poll and registers its
            // waker with the Notify before we send the notification.
            tokio::task::yield_now().await;

            // This calls wake_by_ref on our TracedWakerData, recording the WakeEvent.
            notify.notify_one();

            join.await.unwrap();
        });

        // Wake events land in the thread-local buffer (capacity 1_024), so a
        // single event will not auto-flush.  Manually drain the buffer into the
        // collector so that the guard flush below picks it up.
        let th = rec.handle().clone();
        test_util::drain_thread_local(th.shared().unwrap());

        // Dropping the runtime + recorder stops the background flush thread, joins
        // it, then performs a final flush: collector → DiskBuffer → trace file.
        drop(runtime);
        drop(rec);

        // Parse the trace file and collect all WakeEvents.
        let sealed = dir.path().join("trace.0.bin");
        let trace_path_str = sealed.to_str().unwrap();
        let reader = TraceReader::new(trace_path_str).unwrap();
        let events = &reader.runtime_events;

        let wake_task_ids: Vec<TaskId> = events
            .iter()
            .filter_map(|e| {
                if let Dial9Event::WakeEvent(w) = e {
                    Some(TaskId(w.woken_task_id))
                } else {
                    None
                }
            })
            .collect();

        assert!(
            !wake_task_ids.is_empty(),
            "expected at least one WakeEvent but got none; all events: {events:#?}"
        );

        let expected = *spawned_id.lock().unwrap();
        assert_ne!(
            expected, UNKNOWN_TASK_ID,
            "spawned task should have a real tokio task ID"
        );
        assert!(
            wake_task_ids.contains(&expected),
            "no WakeEvent with woken_task_id={expected:?}; recorded wake_task_ids={wake_task_ids:?}"
        );
    }
}
