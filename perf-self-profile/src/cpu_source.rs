//! CPU and scheduler profiling as a [`dial9_core::source::Source`].
//!
//! Provides two [`Source`] implementations that feed CPU stack samples
//! into the dial9 trace stream without any tokio dependency:
//!
//! - [`CpuProfiler`] — process-wide frequency-based CPU sampling.
//! - [`SchedProfiler`] — per-worker-thread context-switch capture.

use crate::sampler::DEFAULT_RING_BUFFER_BYTES;
use crate::{ActiveCpuBackend, EventSource, PerfSampler, SamplerConfig, SamplingMode, sys};
use dial9_core::clock::clock_monotonic_ns;
use dial9_core::encoder::{Encodable, ThreadLocalEncoder};
use dial9_core::rate_limited;
use dial9_core::source::{FlushContext, Source};
use dial9_trace_format::encoder::FxHashMap;
use dial9_trace_format::types::{EventEncoder, FieldType};
use dial9_trace_format::{InternedStackFrames, InternedString, TraceEvent, TraceField};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;

// ── Wire sentinel ───────────────────────────────────────────────────────────

/// Worker ID sentinel used when the sample's worker is not yet known.
/// Attribution happens at analysis time via tid ↔ park/unpark mapping.
const WORKER_ID_UNKNOWN: u64 = 255;

// ── CpuSampleSource ─────────────────────────────────────────────────────────

/// What triggered a CPU sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CpuSampleSource {
    /// Periodic CPU profiling sample (frequency-based).
    CpuProfile = 0,
    /// Context switch captured by per-thread sched event tracking.
    SchedEvent = 1,
}

impl TraceField for CpuSampleSource {
    fn field_type() -> FieldType {
        FieldType::U8
    }
    fn encode<W: Write>(&self, enc: &mut EventEncoder<'_, W>) -> io::Result<()> {
        enc.write_u8(*self as u8)
    }
}

// ── CpuSampleEvent (wire format) ────────────────────────────────────────────

#[derive(TraceEvent)]
#[traceevent(wire_slot)]
struct CpuSampleEvent {
    #[traceevent(timestamp)]
    timestamp_ns: u64,
    /// Worker ID on the wire. Always `WORKER_ID_UNKNOWN`; analysis resolves
    /// worker attribution via tid ↔ park/unpark mapping.
    worker_id: u64,
    tid: u32,
    source: CpuSampleSource,
    thread_name: Option<InternedString>,
    callchain: InternedStackFrames,
    /// CPU the sample was taken on, if the backend could determine it.
    ///
    /// Widened to `u64` on the wire so the field encodes as `OptionalVarint`:
    /// 1 byte when absent, typically 2 bytes (tag + small-varint) when present.
    cpu: Option<u64>,
}

// ── CpuSamplesLostEvent (wire format) ───────────────────────────────────────

/// Samples a profiler dropped on full sample buffers, written by the flush
/// that found them.
#[derive(TraceEvent)]
#[traceevent(wire_slot)]
pub(crate) struct CpuSamplesLostEvent {
    /// When the loss was found; the samples were dropped before this.
    #[traceevent(timestamp)]
    timestamp_ns: u64,
    /// The profiler that dropped them.
    source: CpuSampleSource,
    /// Samples dropped since the profiler's previous flush.
    lost: u64,
    /// Samples dropped since the profiler started.
    #[traceevent(kind = "counter")]
    total_lost: u64,
}

// ── Internal types ──────────────────────────────────────────────────────────

/// Interned thread name, shared across drain calls so short-lived threads
/// are captured before `/proc/self/task/<tid>/comm` disappears.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ThreadName(Arc<str>);

impl ThreadName {
    fn new(name: String) -> Self {
        Self(name.into())
    }

    fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}

/// A raw CPU sample before worker-id resolution.
pub(crate) struct RawCpuSample {
    pub tid: u32,
    pub timestamp_nanos: u64,
    pub callchain: Vec<u64>,
    pub source: CpuSampleSource,
    pub cpu: Option<u32>,
}

/// Encodable wrapper for a raw sample. Interning of `thread_name` and
/// `callchain` happens in [`Encodable::encode`] against the thread-local
/// encoder's pools.
struct CpuSampleData {
    timestamp_nanos: u64,
    tid: u32,
    thread_name: Option<ThreadName>,
    source: CpuSampleSource,
    callchain: Vec<u64>,
    cpu: Option<u32>,
}

impl Encodable for CpuSampleData {
    fn encode(&self, enc: &mut ThreadLocalEncoder<'_>) {
        let thread_name = self
            .thread_name
            .as_ref()
            .map(|n| enc.intern_string(n.as_str()));
        let callchain = enc.intern_stack_frames(&self.callchain);
        enc.encode(&CpuSampleEvent {
            timestamp_ns: self.timestamp_nanos,
            worker_id: WORKER_ID_UNKNOWN,
            tid: self.tid,
            source: self.source,
            thread_name,
            callchain,
            cpu: self.cpu.map(u64::from),
        });
    }
}

// ── Platform helper ─────────────────────────────────────────────────────────

/// Read the thread name from `/proc/self/task/<tid>/comm`.
/// Returns `None` if the file can't be read.
pub(crate) fn read_thread_name(tid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// ── Config types ────────────────────────────────────────────────────────────

/// Which CPU profiling backend to use.
///
/// The backend determines how stack samples are collected. Each variant only
/// exposes configuration knobs that the backend actually supports, making
/// invalid combinations (e.g. ctimer + kernel stacks) unrepresentable.
///
/// # `DIAL9_FORCE_CTIMER` interaction
///
/// The `DIAL9_FORCE_CTIMER` environment variable is only respected by
/// [`Auto`](CpuBackend::Auto). When [`Perf`](CpuBackend::Perf) or
/// [`Ctimer`](CpuBackend::Ctimer) is specified explicitly, the env var is
/// ignored — the caller has already made a deterministic choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CpuBackend {
    /// Try perf first; falls back to ctimer if `perf_event_open` is blocked.
    Auto,
    /// Perf backend via `perf_event_open`. Fails if perf is blocked.
    Perf,
    /// Ctimer backend (userspace frame-pointer unwinding via `SIGPROF`).
    Ctimer,
}

/// Configuration for CPU profiling integration.
///
/// # Examples
///
/// ```ignore
/// use dial9_perf_self_profile::{CpuProfilingConfig, EventSource};
///
/// // Default: try perf, fall back to ctimer:
/// let config = CpuProfilingConfig::default();
///
/// // Explicit perf with kernel stacks:
/// let config = CpuProfilingConfig::with_perf_backend()
///     .event_source(EventSource::SwCpuClock)
///     .include_kernel(true);
///
/// // Explicit ctimer:
/// let config = CpuProfilingConfig::with_ctimer_backend();
/// ```
#[derive(Debug, Clone)]
pub struct CpuProfilingConfig {
    frequency_hz: u64,
    backend: CpuBackend,
    event_source: EventSource,
    include_kernel: bool,
    snapshot_kallsyms: bool,
    ring_buffer_bytes: Option<NonZeroUsize>,
    recover_leaf_callers: bool,
}

impl Default for CpuProfilingConfig {
    fn default() -> Self {
        Self {
            frequency_hz: 99,
            backend: CpuBackend::Auto,
            event_source: EventSource::SwCpuClock,
            include_kernel: false,
            snapshot_kallsyms: false,
            ring_buffer_bytes: None,
            recover_leaf_callers: false,
        }
    }
}

impl CpuProfilingConfig {
    // ── Constructors ────────────────────────────────────────────────────────

    /// Use the **perf** backend exclusively — no ctimer fallback.
    ///
    /// Fails at start time if `perf_event_open` is blocked. Use this when you
    /// need capabilities only perf can provide (kernel stacks, hardware
    /// counters, event-based sources).
    pub fn with_perf_backend() -> Self {
        Self {
            backend: CpuBackend::Perf,
            ..Self::default()
        }
    }

    /// Use the **ctimer** backend exclusively — no perf attempt.
    ///
    /// Avoids perf's per-CPU inherited context overhead entirely. Only supports
    /// frequency-based userspace CPU-time sampling (frame-pointer unwinding via
    /// `SIGPROF`). Cannot capture kernel stacks or hardware events.
    pub fn with_ctimer_backend() -> Self {
        Self {
            backend: CpuBackend::Ctimer,
            ..Self::default()
        }
    }

    // ── Setters ─────────────────────────────────────────────────────────────

    /// Sampling frequency in Hz. Default: 99 (low overhead).
    pub fn frequency_hz(mut self, hz: u64) -> Self {
        self.frequency_hz = hz;
        self
    }

    /// Which perf event source to sample on. Default: `SwCpuClock`.
    ///
    /// Ignored by [`Ctimer`](CpuBackend::Ctimer).
    pub fn event_source(mut self, source: EventSource) -> Self {
        self.event_source = source;
        self
    }

    /// Whether to include kernel stack frames. Default: `false`.
    ///
    /// Ignored by [`Ctimer`](CpuBackend::Ctimer).
    pub fn include_kernel(mut self, yes: bool) -> Self {
        self.include_kernel = yes;
        self
    }

    /// Copy `/proc/kallsyms` into memory when the recorder is built and symbolize kernel frames
    /// against the copy, so they still resolve after a privileged process drops to a user that
    /// `kernel.kptr_restrict=1` masks addresses for. Build the recorder before dropping
    /// privileges. Needs kernel frames to exist at all: `include_kernel(true)` here (perf
    /// backend) or on `SchedEventConfig`. Kernel modules loaded after the snapshot are not
    /// resolved; the copy stays in memory for the recorder's lifetime.
    ///
    /// The copy is as private as the process: a same-user process can read it through
    /// `/proc/<pid>/fd/` only if this process is dumpable after the drop
    /// (`prctl(PR_SET_DUMPABLE, 1)` or `fs.suid_dumpable=1`), so prefer `fs.suid_dumpable=2`
    /// over re-enabling dumpability if you need core dumps.
    ///
    /// Does not help a process that is never privileged, or `kptr_restrict=2` (falls back to
    /// live `/proc/kallsyms` with a warning). Only affects dial9's default pipeline.
    /// Default: `false`.
    pub fn snapshot_kallsyms(mut self, yes: bool) -> Self {
        self.snapshot_kallsyms = yes;
        self
    }

    /// Size of each per-CPU perf ring buffer, in bytes. Default: 512 KiB. See
    /// [`SamplerConfig::ring_buffer_size`]. Dropped samples are reported as
    /// `CpuSamplesLostEvent`s in the trace.
    ///
    /// Ignored by [`Ctimer`](CpuBackend::Ctimer).
    pub fn ring_buffer_size(mut self, bytes: NonZeroUsize) -> Self {
        self.ring_buffer_bytes = Some(bytes);
        self
    }

    /// Recover a frameless leaf function's immediate caller from the link
    /// register. Default: `false`.
    ///
    /// On 64-bit Arm, Rust gives leaf functions no frame record by default, so
    /// a frame-pointer stack walk skips each leaf's immediate caller. With this
    /// on, that frame is put back, so `-C force-frame-pointers=yes` is not
    /// needed to see it. Costs one 64-bit value per perf sample and a table of
    /// function start addresses built once per process. Does nothing on other
    /// architectures. See `docs/design/leaf-caller-recovery.md`.
    pub fn recover_leaf_callers(mut self, yes: bool) -> Self {
        self.recover_leaf_callers = yes;
        self
    }

    /// The sampler settings this config starts. Ctimer cannot sample kernel
    /// stacks or other event sources, so those are left at their defaults.
    fn sampler_config(&self) -> SamplerConfig {
        let base = SamplerConfig::default()
            .sampling(SamplingMode::FrequencyHz(self.frequency_hz))
            .recover_leaf_callers(self.recover_leaf_callers);
        match self.backend {
            CpuBackend::Ctimer => base.include_kernel(false),
            CpuBackend::Auto | CpuBackend::Perf => base
                .event_source(self.event_source)
                .include_kernel(self.include_kernel)
                .ring_buffer_size(self.ring_buffer_bytes.unwrap_or(DEFAULT_RING_BUFFER_BYTES)),
        }
    }
}

/// Configuration for per-thread sched event capture (context switches).
///
/// Uses `perf_event_open` with `SwContextSwitches` in per-thread mode, so each
/// tracked thread gets its own perf fd: Tokio workers on their first poll/park,
/// other threads when they call `Dial9Handle::track_current_thread`.
///
/// Each tracked thread also gets its own perf ring buffer, sized by
/// [`ring_buffer_size`](Self::ring_buffer_size).
#[derive(Debug, Clone, Default)]
pub struct SchedEventConfig {
    sampling_interval: Option<u64>,
    include_kernel: bool,
    ring_buffer_bytes: Option<NonZeroUsize>,
    recover_leaf_callers: bool,
}

impl SchedEventConfig {
    /// Record every Nth context switch. Default records every event.
    pub fn sampling_interval(mut self, n: u64) -> Self {
        self.sampling_interval = Some(n);
        self
    }

    /// Include kernel stack frames in callchains.
    pub fn include_kernel(mut self, yes: bool) -> Self {
        self.include_kernel = yes;
        self
    }

    /// Size of each tracked thread's perf ring buffer, in bytes. Default:
    /// 512 KiB. See [`SamplerConfig::ring_buffer_size`]. Dropped context
    /// switches are reported as `CpuSamplesLostEvent`s in the trace.
    pub fn ring_buffer_size(mut self, bytes: NonZeroUsize) -> Self {
        self.ring_buffer_bytes = Some(bytes);
        self
    }

    /// Recover a frameless leaf function's immediate caller from the link
    /// register. Default: `false`.
    ///
    /// On 64-bit Arm, Rust gives leaf functions no frame record by default, so
    /// a frame-pointer stack walk skips each leaf's immediate caller. With this
    /// on, that frame is put back, so `-C force-frame-pointers=yes` is not
    /// needed to see it. Costs one 64-bit value per perf sample and a table of
    /// function start addresses built once per process. Does nothing on other
    /// architectures. See `docs/design/leaf-caller-recovery.md`.
    pub fn recover_leaf_callers(mut self, yes: bool) -> Self {
        self.recover_leaf_callers = yes;
        self
    }

    /// The sampler settings this config starts.
    fn sampler_config(&self) -> SamplerConfig {
        SamplerConfig::default()
            .event_source(EventSource::SwContextSwitches)
            .sampling(SamplingMode::Period(self.sampling_interval.unwrap_or(1)))
            .include_kernel(self.include_kernel)
            .ring_buffer_size(self.ring_buffer_bytes.unwrap_or(DEFAULT_RING_BUFFER_BYTES))
            .recover_leaf_callers(self.recover_leaf_callers)
    }
}

/// Running count of samples a profiler's buffers dropped.
#[derive(Debug, Default)]
struct LostSamples {
    total: u64,
}

impl LostSamples {
    /// Add the samples `sampler` dropped since the last call and return the
    /// event reporting them, if there were any. Call after a drain.
    fn collect(
        &mut self,
        sampler: &mut PerfSampler,
        source: CpuSampleSource,
    ) -> Option<CpuSamplesLostEvent> {
        self.record(sampler.take_lost_samples(), source)
    }

    fn record(&mut self, lost: u64, source: CpuSampleSource) -> Option<CpuSamplesLostEvent> {
        if lost == 0 {
            return None;
        }
        self.total = self.total.saturating_add(lost);
        let name = match source {
            CpuSampleSource::CpuProfile => "CPU",
            CpuSampleSource::SchedEvent => "sched event",
        };
        rate_limited!(std::time::Duration::from_secs(60), key = name, {
            tracing::warn!(
                "{name} profiler dropped {lost} samples: sample buffer filled before it was \
                 flushed ({} dropped in total)",
                self.total
            );
        });
        Some(CpuSamplesLostEvent {
            timestamp_ns: clock_monotonic_ns(),
            source,
            lost,
            total_lost: self.total,
        })
    }
}

// ── CpuProfiler ─────────────────────────────────────────────────────────────

/// Process-wide CPU profiler. Registers a `perf_event_open` sampler and
/// drains raw stack traces into the trace stream on each flush cycle.
///
/// Worker attribution is left to analysis; each sample carries only its OS
/// `tid`, which the viewer maps to a worker via park/unpark events.
pub struct CpuProfiler {
    sampler: PerfSampler,
    pid: u32,
    /// OS tid → thread name, eagerly cached at drain time so short-lived
    /// threads are captured before they exit and their `comm` file disappears.
    tid_to_name: FxHashMap<u32, ThreadName>,
    /// Named tracked threads that stopped. Their names leave `tid_to_name`
    /// after the next drain: their last samples keep the name, and a thread
    /// that reuses the tid after that drain reads its own.
    stopped_tids: Vec<u32>,
    /// Original config retained for segment metadata emission.
    config: CpuProfilingConfig,
    /// The active backend, selected after Auto resolution.
    active_backend: ActiveCpuBackend,
    /// Whether segment metadata has been emitted yet (emit-once).
    metadata_emitted: bool,
    /// Effective snapshot state, set when `segment_processor()` builds the processor; `None`
    /// when not requested or when a custom pipeline bypassed it, so the key is never a false
    /// claim.
    kallsyms_snapshot: Option<bool>,
    /// CPU samples from this process drained since start.
    samples_drained: u64,
    /// Samples dropped on full sample buffers.
    lost: LostSamples,
}

impl std::fmt::Debug for CpuProfiler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuProfiler")
            .field("pid", &self.pid)
            .field("backend", &self.active_backend)
            .finish_non_exhaustive()
    }
}

impl CpuProfiler {
    /// [`Source::name`] of the CPU profiler. The runtime builder keys off this
    /// to decide whether the pipeline symbolizes.
    pub const SOURCE_NAME: &'static str = "cpu_profile";

    /// Start the process-wide CPU profiler with the given config.
    pub fn start(config: CpuProfilingConfig) -> io::Result<Self> {
        let sampler_config = config.sampler_config();
        let sampler = match config.backend {
            CpuBackend::Auto => PerfSampler::start(sampler_config)?,
            CpuBackend::Perf => PerfSampler::start_perf_only(sampler_config)?,
            CpuBackend::Ctimer => PerfSampler::start_ctimer_only(sampler_config)?,
        };
        // `Auto` resolves inside the sampler, which reports what it picked.
        let active_backend = sampler.active_backend();
        Ok(Self {
            sampler,
            pid: std::process::id(),
            tid_to_name: FxHashMap::default(),
            stopped_tids: Vec::new(),
            config,
            active_backend,
            metadata_emitted: false,
            kallsyms_snapshot: None,
            samples_drained: 0,
            lost: LostSamples::default(),
        })
    }

    /// Backend selected at start; `Auto` resolves to one of them.
    pub fn active_backend(&self) -> &ActiveCpuBackend {
        &self.active_backend
    }

    /// CPU samples from this process drained since start. Updated on the flush
    /// thread each flush cycle while recording; unchanged while paused.
    pub fn samples_drained(&self) -> u64 {
        self.samples_drained
    }

    /// Samples dropped since start because a sample buffer filled before it
    /// was drained. Updated like [`samples_drained`](Self::samples_drained).
    pub fn samples_lost(&self) -> u64 {
        self.lost.total
    }

    /// Drain all pending perf samples as raw (tid, callchain) tuples.
    ///
    /// Filters out child-process samples (perf `inherit` leaks them).
    /// Eagerly caches thread names for non-worker tids. Returns the event
    /// reporting samples dropped since the previous drain, if any.
    pub(crate) fn drain(
        &mut self,
        mut f: impl FnMut(RawCpuSample, Option<&ThreadName>),
    ) -> Option<CpuSamplesLostEvent> {
        let pid = self.pid;
        self.sampler.for_each_sample(|sample| {
            if sample.pid != pid {
                return;
            }
            self.samples_drained = self.samples_drained.saturating_add(1);
            if !self.tid_to_name.contains_key(&sample.tid)
                && let Some(name) = read_thread_name(sample.tid)
            {
                self.tid_to_name.insert(sample.tid, ThreadName::new(name));
            }
            let thread_name = self.tid_to_name.get(&sample.tid);
            f(
                RawCpuSample {
                    tid: sample.tid,
                    timestamp_nanos: sample.time,
                    callchain: sample.callchain.clone(),
                    source: CpuSampleSource::CpuProfile,
                    cpu: sample.cpu,
                },
                thread_name,
            );
        });
        let lost = self
            .lost
            .collect(&mut self.sampler, CpuSampleSource::CpuProfile);
        self.evict_stopped_names();
        lost
    }

    /// Forget the names of threads that stopped before this drain; their last
    /// samples were just named. A thread still alive after its stop can end up
    /// with a name that is never evicted: one first named after its stop, or
    /// one named again after this eviction. A perf sample taken during the
    /// thread's exit that misses this drain has no name.
    fn evict_stopped_names(&mut self) {
        for tid in self.stopped_tids.drain(..) {
            self.tid_to_name.remove(&tid);
        }
    }
}

impl Source for CpuProfiler {
    fn flush(&mut self, ctx: &FlushContext<'_>) {
        let lost = self.drain(|raw, thread_name| {
            // worker_id is always UNKNOWN; analysis attributes via tid.
            ctx.record_event(&CpuSampleData {
                timestamp_nanos: raw.timestamp_nanos,
                tid: raw.tid,
                source: raw.source,
                callchain: raw.callchain,
                thread_name: thread_name.cloned(),
                cpu: raw.cpu,
            });
        });
        if let Some(lost) = lost {
            ctx.record_event(&lost);
        }
    }

    /// Perf samples the whole process, so this only matters for the ctimer
    /// fallback, which arms a timer per thread.
    fn on_thread_start(&mut self) -> io::Result<()> {
        crate::register_current_thread()
    }

    fn on_recording_disabled(&mut self) {
        self.sampler.disable();
    }

    fn on_recording_enabled(&mut self) {
        self.sampler.enable();
    }

    fn on_thread_stop(&mut self) {
        crate::unregister_current_thread();
        let tid = dial9_core::thread::current_tid();
        // Only a named thread has anything to evict, and once is enough: the
        // list never outgrows `tid_to_name`, even while recording is paused
        // and nothing drains.
        if self.tid_to_name.contains_key(&tid) && !self.stopped_tids.contains(&tid) {
            self.stopped_tids.push(tid);
        }
    }

    fn name(&self) -> &'static str {
        Self::SOURCE_NAME
    }

    #[cfg(feature = "symbolize-processor")]
    fn segment_processor(&mut self) -> Option<Box<dyn dial9_core::pipeline::SegmentProcessor>> {
        if !self.config.snapshot_kallsyms {
            return Some(Box::new(crate::SymbolizeProcessor::new()));
        }
        let snapshot = crate::SymbolizeProcessor::try_with_kallsyms_snapshot();
        self.kallsyms_snapshot = Some(snapshot.is_ok());
        let processor = snapshot.unwrap_or_else(|e| {
            tracing::warn!(
                target: "dial9_offline_symbolizer",
                error = %e,
                "kallsyms snapshot failed, kernel frames will use live /proc/kallsyms"
            );
            crate::SymbolizeProcessor::new()
        });
        Some(Box::new(processor))
    }

    fn segment_metadata(&mut self, out: &mut Vec<(String, String)>) {
        if self.metadata_emitted {
            return;
        }
        self.metadata_emitted = true;
        out.push(("cpu.profile.enabled".to_string(), "true".to_string()));
        out.push((
            "cpu.profile.frequency_hz".to_string(),
            self.config.frequency_hz.to_string(),
        ));
        out.push((
            "cpu.profile.backend".to_string(),
            self.active_backend.as_str().to_string(),
        ));
        out.push((
            "cpu.profile.recover_leaf_callers".to_string(),
            self.config.recover_leaf_callers.to_string(),
        ));
        // "false": requested, but fell back to live /proc/kallsyms.
        if let Some(active) = self.kallsyms_snapshot {
            out.push((
                "cpu.profile.kallsyms_snapshot".to_string(),
                active.to_string(),
            ));
        }
        out.extend(sys::system_metadata());
        // When ctimer is the active backend, it always samples thread CPU time
        // (CLOCK_THREAD_CPUTIME_ID), regardless of what EventSource was
        // originally requested. Report the *effective* source honestly.
        #[allow(unreachable_patterns)]
        let event_source_name = if self.active_backend == ActiveCpuBackend::Ctimer {
            "sw_cpu_clock"
        } else {
            match self.config.event_source {
                EventSource::SwCpuClock => "sw_cpu_clock",
                EventSource::SwTaskClock => "sw_task_clock",
                EventSource::HwCpuCycles => "hw_cpu_cycles",
                EventSource::SwContextSwitches => "sw_context_switches",
                EventSource::Tracepoint(id) => {
                    out.push((
                        "cpu.profile.event_source".to_string(),
                        format!("tracepoint:{id}"),
                    ));
                    return;
                }
                _ => "unknown",
            }
        };
        out.push((
            "cpu.profile.event_source".to_string(),
            event_source_name.to_string(),
        ));
    }
}

// ── SchedProfiler ────────────────────────────────────────────────────────────

/// Per-thread sched event profiler. Captures context switches for each
/// thread that calls [`on_thread_start`](Source::on_thread_start).
pub struct SchedProfiler {
    sampler: PerfSampler,
    /// Original config retained for segment metadata emission.
    config: SchedEventConfig,
    /// Whether segment metadata has been emitted yet (emit-once).
    metadata_emitted: bool,
    /// Scheduler samples drained since start.
    samples_drained: u64,
    /// Samples dropped on full ring buffers.
    lost: LostSamples,
}

impl std::fmt::Debug for SchedProfiler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedProfiler")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SchedProfiler {
    /// Create a new sched profiler with the given config.
    pub fn new(config: SchedEventConfig) -> io::Result<Self> {
        let sampler = PerfSampler::new_per_thread(config.sampler_config())?;
        Ok(Self {
            sampler,
            config,
            metadata_emitted: false,
            samples_drained: 0,
            lost: LostSamples::default(),
        })
    }

    /// Scheduler samples drained since start. Updated on the flush thread each
    /// flush cycle while recording; unchanged while paused.
    pub fn samples_drained(&self) -> u64 {
        self.samples_drained
    }

    /// Context switches dropped since start because a thread's ring buffer
    /// filled before it was drained. Updated like
    /// [`samples_drained`](Self::samples_drained).
    pub fn samples_lost(&self) -> u64 {
        self.lost.total
    }

    pub(crate) fn track_current_thread(&mut self) -> io::Result<()> {
        self.sampler.track_current_thread()
    }

    pub(crate) fn stop_tracking_current_thread(&mut self) {
        self.sampler.stop_tracking_current_thread()
    }

    /// Drain all pending context switches. Returns the event reporting
    /// samples dropped since the previous drain, if any.
    pub(crate) fn drain(&mut self, mut f: impl FnMut(RawCpuSample)) -> Option<CpuSamplesLostEvent> {
        self.sampler.for_each_sample(|sample| {
            self.samples_drained = self.samples_drained.saturating_add(1);
            f(RawCpuSample {
                tid: sample.tid,
                timestamp_nanos: sample.time,
                callchain: sample.callchain.clone(),
                source: CpuSampleSource::SchedEvent,
                cpu: sample.cpu,
            });
        });
        self.lost
            .collect(&mut self.sampler, CpuSampleSource::SchedEvent)
    }
}

impl Source for SchedProfiler {
    fn flush(&mut self, ctx: &FlushContext<'_>) {
        let lost = self.drain(|raw| {
            // worker_id left UNKNOWN; attributed by tid at analysis.
            ctx.record_event(&CpuSampleData {
                timestamp_nanos: raw.timestamp_nanos,
                tid: raw.tid,
                source: raw.source,
                callchain: raw.callchain,
                thread_name: None,
                cpu: raw.cpu,
            });
        });
        if let Some(lost) = lost {
            ctx.record_event(&lost);
        }
    }

    fn on_thread_start(&mut self) -> io::Result<()> {
        self.track_current_thread()
    }

    fn on_thread_stop(&mut self) {
        self.stop_tracking_current_thread();
    }

    fn on_recording_disabled(&mut self) {
        self.sampler.disable();
    }

    fn on_recording_enabled(&mut self) {
        self.sampler.enable();
    }

    fn name(&self) -> &'static str {
        "sched"
    }

    fn segment_metadata(&mut self, out: &mut Vec<(String, String)>) {
        if self.metadata_emitted {
            return;
        }
        self.metadata_emitted = true;
        out.push(("sched.profile.enabled".to_string(), "true".to_string()));
        // Always report the effective sample interval. The default is 1
        // (every context switch), matching the Period(1) used in construction.
        let effective_interval = self.config.sampling_interval.unwrap_or(1);
        out.push((
            "sched.profile.sample_interval".to_string(),
            effective_interval.to_string(),
        ));
    }
}

#[cfg(test)]
mod lost_samples_tests {
    use super::{CpuSampleSource, LostSamples};
    use dial9_trace_format::decoder::{DecodedFrame, Decoder};
    use dial9_trace_format::encoder::Encoder;
    use dial9_trace_format::types::FieldValue;

    #[test]
    fn each_loss_is_reported_with_the_running_total() {
        let mut lost = LostSamples::default();
        let mut report = |n| {
            lost.record(n, CpuSampleSource::SchedEvent)
                .map(|event| (event.lost, event.total_lost))
        };

        assert_eq!(report(0), None, "nothing lost, nothing reported");
        assert_eq!(report(7), Some((7, 7)));
        assert_eq!(report(0), None);
        assert_eq!(report(2), Some((2, 9)));
    }

    #[test]
    fn lost_event_round_trips() {
        let event = LostSamples { total: 4 }
            .record(3, CpuSampleSource::SchedEvent)
            .expect("a loss is reported");
        let mut enc = Encoder::new();
        enc.write(&event).unwrap();
        let bytes = enc.finish();

        let values = Decoder::new(&bytes)
            .unwrap()
            .decode_all()
            .into_iter()
            .find_map(|frame| match frame {
                DecodedFrame::Event { values, .. } => Some(values),
                _ => None,
            })
            .expect("event frame");
        assert_eq!(
            values,
            [
                FieldValue::Varint(CpuSampleSource::SchedEvent as u64),
                FieldValue::Varint(3),
                FieldValue::Varint(7),
            ]
        );
    }
}

#[cfg(test)]
mod cpu_sample_round_trip_tests {
    use super::{CpuSampleEvent, CpuSampleSource, WORKER_ID_UNKNOWN};
    use dial9_trace_format::decoder::{DecodedFrame, Decoder};
    use dial9_trace_format::encoder::Encoder;
    use dial9_trace_format::types::FieldValue;

    /// Encode a `CpuSampleEvent` with the given `cpu` and decode it back to the
    /// event frame's `(timestamp, field values)`.
    fn round_trip(cpu: Option<u64>) -> (u64, Vec<FieldValue>) {
        let mut enc = Encoder::new();
        let thread_name = enc.intern_string("tokio-runtime-worker").unwrap();
        let callchain = enc
            .intern_stack_frames(&[0xdead_beef, 0xcafe_babe])
            .unwrap();
        enc.write(&CpuSampleEvent {
            timestamp_ns: 7_000_000,
            worker_id: WORKER_ID_UNKNOWN,
            tid: 9999,
            source: CpuSampleSource::CpuProfile,
            thread_name: Some(thread_name),
            callchain,
            cpu,
        })
        .unwrap();
        let bytes = enc.finish();

        Decoder::new(&bytes)
            .unwrap()
            .decode_all()
            .into_iter()
            .find_map(|frame| match frame {
                DecodedFrame::Event {
                    timestamp_ns,
                    values,
                    ..
                } => Some((timestamp_ns, values)),
                _ => None,
            })
            .expect("event frame")
    }

    #[test]
    fn cpu_sample_event_round_trips_with_cpu() {
        let (timestamp_ns, values) = round_trip(Some(3));
        assert_eq!(timestamp_ns, 7_000_000);
        assert_eq!(values[1], FieldValue::Varint(9999)); // tid
        // `cpu` is the last field; `Some(3)` encodes as an OptionalVarint.
        assert_eq!(*values.last().unwrap(), FieldValue::Varint(3));
    }

    #[test]
    fn cpu_sample_event_round_trips_without_cpu() {
        let (_timestamp_ns, values) = round_trip(None);
        // An absent `cpu` decodes as `FieldValue::None`.
        assert_eq!(*values.last().unwrap(), FieldValue::None);
    }
}

#[cfg(test)]
mod thread_name_tests {
    use super::*;
    use crate::test_support::ctimer_state_lock;
    use dial9_core::source::Source;

    /// Run `on_thread_stop` twice on a new thread, optionally naming it
    /// first. Returns its tid.
    fn stop_thread(profiler: &mut CpuProfiler, named: bool) -> u32 {
        std::thread::scope(|s| {
            s.spawn(|| {
                let tid = dial9_core::thread::current_tid();
                if named {
                    profiler
                        .tid_to_name
                        .insert(tid, ThreadName::new("stopped-thread".into()));
                }
                profiler.on_thread_stop();
                // A thread can be tracked and stopped again.
                profiler.on_thread_stop();
                tid
            })
            .join()
            .unwrap()
        })
    }

    /// A named thread that stops twice is pending once, so the list never
    /// outgrows `tid_to_name`. Eviction itself is covered through the public
    /// API in `tests/thread_name_eviction.rs`.
    #[test]
    fn named_thread_stopping_twice_is_pending_once() {
        // `Auto` falls back to ctimer when perf is blocked.
        let _ctimer = ctimer_state_lock();
        let Ok(mut profiler) = CpuProfiler::start(CpuProfilingConfig::default()) else {
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };
        let tid = stop_thread(&mut profiler, true);
        assert_eq!(profiler.stopped_tids, [tid]);
    }

    /// A thread with no cached name has nothing to evict, so its stop isn't
    /// recorded: the list stays bounded by `tid_to_name` while recording is
    /// paused.
    #[test]
    fn unnamed_thread_stop_records_nothing() {
        // `Auto` falls back to ctimer when perf is blocked.
        let _ctimer = ctimer_state_lock();
        let Ok(mut profiler) = CpuProfiler::start(CpuProfilingConfig::default()) else {
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };
        stop_thread(&mut profiler, false);
        assert!(profiler.stopped_tids.is_empty());
    }
}

#[cfg(test)]
mod sampler_config_tests {
    use super::*;
    use rstest::rstest;

    /// Every way of starting a profiler must pass the setting to the sampler.
    /// Pure: needs no perf access, so it runs everywhere.
    #[rstest]
    fn cpu_config_passes_recover_leaf_callers_to_the_sampler(
        #[values(
            CpuProfilingConfig::default(),
            CpuProfilingConfig::with_perf_backend(),
            CpuProfilingConfig::with_ctimer_backend()
        )]
        config: CpuProfilingConfig,
        #[values(true, false)] recover: bool,
    ) {
        let sampler = config.recover_leaf_callers(recover).sampler_config();
        assert_eq!(sampler.recover_leaf_callers, recover);
    }

    #[rstest]
    fn sched_config_passes_recover_leaf_callers_to_the_sampler(
        #[values(true, false)] recover: bool,
    ) {
        let sampler = SchedEventConfig::default()
            .recover_leaf_callers(recover)
            .sampler_config();
        assert_eq!(sampler.recover_leaf_callers, recover);
    }

    /// The configured perf ring size reaches the sampler; ctimer has no ring.
    #[rstest]
    #[case::auto(CpuProfilingConfig::default(), true)]
    #[case::perf(CpuProfilingConfig::with_perf_backend(), true)]
    #[case::ctimer(CpuProfilingConfig::with_ctimer_backend(), false)]
    fn cpu_config_passes_the_ring_buffer_size(
        #[case] config: CpuProfilingConfig,
        #[case] passed: bool,
    ) {
        let size = NonZeroUsize::new(64 * 1024).unwrap();
        let sampler = config.ring_buffer_size(size).sampler_config();
        let want = if passed {
            size
        } else {
            DEFAULT_RING_BUFFER_BYTES
        };
        assert_eq!(sampler.ring_buffer_bytes, want);
    }

    #[test]
    fn sched_config_passes_the_ring_buffer_size() {
        let size = NonZeroUsize::new(64 * 1024).unwrap();
        let sampler = SchedEventConfig::default()
            .ring_buffer_size(size)
            .sampler_config();
        assert_eq!(sampler.ring_buffer_bytes, size);
    }

    /// Ctimer cannot sample kernel stacks, whatever the config asks for.
    #[test]
    fn ctimer_never_asks_for_kernel_stacks() {
        let sampler = CpuProfilingConfig::with_ctimer_backend()
            .include_kernel(true)
            .sampler_config();
        assert!(!sampler.include_kernel);
    }
}

#[cfg(test)]
mod disable_stops_sampling_tests {
    use super::*;
    use dial9_core::source::Source;
    use std::time::{Duration, Instant};

    /// Burn CPU on the calling thread for `dur`, so a process-wide CPU
    /// sampler has something to sample.
    fn burn_cpu(dur: Duration) {
        let start = Instant::now();
        let mut x: u64 = 0;
        while start.elapsed() < dur {
            x = std::hint::black_box(x.wrapping_add(1));
        }
    }

    fn count_samples(profiler: &mut CpuProfiler) -> usize {
        let mut n = 0;
        profiler.drain(|_, _| n += 1);
        n
    }

    #[test]
    fn disable_stops_sampling_enable_resumes_it() {
        let Ok(mut profiler) = CpuProfiler::start(CpuProfilingConfig::default()) else {
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };

        burn_cpu(Duration::from_millis(50));
        profiler.on_recording_disabled();
        // Drain *after* disabling: perf samples the whole process, so other
        // tests' threads could otherwise land samples between drain and pause.
        count_samples(&mut profiler);
        burn_cpu(Duration::from_millis(200));
        let while_disabled = count_samples(&mut profiler);
        assert_eq!(
            while_disabled, 0,
            "the CPU sampler kept producing samples after on_recording_disabled; \
             disable() must stop the OS sampler, not just the flush-loop drain"
        );

        profiler.on_recording_enabled();
        burn_cpu(Duration::from_millis(200));
        let while_enabled = count_samples(&mut profiler);
        assert!(
            while_enabled > 0,
            "the CPU sampler produced no samples after on_recording_enabled; \
             enable() must resume it"
        );
    }

    #[test]
    fn sched_disable_stops_sampling_enable_resumes_it() {
        let Ok(mut profiler) = SchedProfiler::new(SchedEventConfig::default()) else {
            eprintln!("skipping: SchedProfiler::new failed (likely no perf access)");
            return;
        };
        if profiler.track_current_thread().is_err() {
            eprintln!("skipping: track_current_thread failed (likely no perf access)");
            return;
        }

        // Blocking on a channel ping-pong switches this thread off and back
        // on each round, which is what SwContextSwitches samples.
        fn force_context_switches(n: u32) {
            let (ping_tx, ping_rx) = std::sync::mpsc::channel::<()>();
            let (pong_tx, pong_rx) = std::sync::mpsc::channel::<()>();
            let peer = std::thread::spawn(move || {
                while ping_rx.recv().is_ok() {
                    if pong_tx.send(()).is_err() {
                        break;
                    }
                }
            });
            for _ in 0..n {
                ping_tx.send(()).expect("peer alive");
                pong_rx.recv().expect("peer alive");
            }
            drop(ping_tx);
            peer.join().expect("ping-pong peer");
        }

        fn count_samples(profiler: &mut SchedProfiler) -> usize {
            let mut n = 0;
            profiler.drain(|_| n += 1);
            n
        }

        force_context_switches(50);
        profiler.on_recording_disabled();
        count_samples(&mut profiler); // drain after pausing; see the CPU test
        force_context_switches(50);
        let while_disabled = count_samples(&mut profiler);
        assert_eq!(
            while_disabled, 0,
            "the sched sampler kept producing samples after on_recording_disabled; \
             disable() must stop the OS sampler, not just the flush-loop drain"
        );

        profiler.on_recording_enabled();
        force_context_switches(50);
        let while_enabled = count_samples(&mut profiler);
        assert!(
            while_enabled > 0,
            "the sched sampler produced no samples after on_recording_enabled; \
             enable() must resume it"
        );
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::test_support::ctimer_state_lock;
    use dial9_core::source::Source;

    /// Leaf-caller recovery is opt-in, and the trace records which way it was
    /// set so a reader can tell a dropped frame from a disabled feature.
    ///
    /// Perf only, never the automatic choice: if perf cannot start, `Auto`
    /// falls back to ctimer, and dropping a ctimer sampler disarms every CPU
    /// timer in the process, starving tests that run alongside this one.
    #[rstest::rstest]
    #[case::default(CpuProfilingConfig::with_perf_backend(), "false")]
    #[case::enabled(CpuProfilingConfig::with_perf_backend().recover_leaf_callers(true), "true")]
    fn cpu_profiler_metadata_reports_recover_leaf_callers(
        #[case] config: CpuProfilingConfig,
        #[case] want: &str,
    ) {
        let Ok(mut profiler) = CpuProfiler::start(config) else {
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };
        let mut meta = Vec::new();
        profiler.segment_metadata(&mut meta);
        let got = meta
            .iter()
            .find(|(k, _)| k == "cpu.profile.recover_leaf_callers")
            .map(|(_, v)| v.as_str());
        assert_eq!(got, Some(want));
    }

    /// CpuProfiler::segment_metadata must report the active backend
    /// ("perf" or "ctimer"), never "auto", even when CpuBackend::Auto was
    /// configured. This test runs on Linux where `start` resolves Auto.
    #[test]
    fn cpu_profiler_metadata_reports_active_backend_not_auto() {
        // `Auto` falls back to ctimer when perf is blocked.
        let _ctimer = ctimer_state_lock();
        // CpuProfiler::start may fail in CI without perf access and without
        // ctimer (rare). If it succeeds, the metadata must not say "auto".
        let config = CpuProfilingConfig::default(); // backend = Auto
        let Ok(mut profiler) = CpuProfiler::start(config) else {
            // Can't start the profiler (e.g. kernel restrictions) — skip test.
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };
        let mut meta = Vec::new();
        profiler.segment_metadata(&mut meta);

        let backend = meta
            .iter()
            .find(|(k, _)| k == "cpu.profile.backend")
            .expect("metadata must contain cpu.profile.backend");
        assert!(
            backend.1 == "perf" || backend.1 == "ctimer",
            "active backend must be 'perf' or 'ctimer', got '{}'",
            backend.1
        );
        assert_ne!(
            backend.1, "auto",
            "metadata must never report 'auto' as the backend"
        );

        // Verify frequency is reported
        let freq = meta
            .iter()
            .find(|(k, _)| k == "cpu.profile.frequency_hz")
            .expect("metadata must contain cpu.profile.frequency_hz");
        assert_eq!(freq.1, "99"); // default frequency

        // Verify emit-once semantics
        let mut meta2 = Vec::new();
        profiler.segment_metadata(&mut meta2);
        assert!(meta2.is_empty(), "metadata should not re-emit");
    }

    #[cfg(all(
        feature = "symbolize-processor",
        any(
            target_os = "linux",
            all(target_os = "android", target_arch = "aarch64")
        )
    ))]
    fn kallsyms_snapshot_metadata(profiler: &mut CpuProfiler) -> Option<String> {
        let mut meta = Vec::new();
        profiler.segment_metadata(&mut meta);
        meta.into_iter()
            .find(|(k, _)| k == "cpu.profile.kallsyms_snapshot")
            .map(|(_, v)| v)
    }

    /// `cpu.profile.kallsyms_snapshot` reports whether the snapshot took effect,
    /// not merely that it was requested; it is absent when not requested.
    #[cfg(all(
        feature = "symbolize-processor",
        any(
            target_os = "linux",
            all(target_os = "android", target_arch = "aarch64")
        )
    ))]
    #[test]
    fn cpu_profiler_metadata_reports_effective_kallsyms_snapshot() {
        // `Auto` falls back to ctimer when perf is blocked.
        let _ctimer = ctimer_state_lock();
        let Ok(mut requested) =
            CpuProfiler::start(CpuProfilingConfig::default().snapshot_kallsyms(true))
        else {
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };
        assert!(requested.segment_processor().is_some());
        let expected = crate::sys::KallsymsSnapshot::capture().is_ok();
        assert_eq!(
            kallsyms_snapshot_metadata(&mut requested),
            Some(expected.to_string())
        );
        drop(requested);

        let Ok(mut not_requested) = CpuProfiler::start(CpuProfilingConfig::default()) else {
            eprintln!("skipping: CpuProfiler::start failed (likely no perf access)");
            return;
        };
        assert!(not_requested.segment_processor().is_some());
        assert_eq!(kallsyms_snapshot_metadata(&mut not_requested), None);
    }

    /// SchedProfiler::segment_metadata must always report the effective
    /// sample_interval (default 1), even when None is configured.
    #[test]
    fn sched_profiler_metadata_reports_default_interval() {
        // SchedProfiler::new requires perf_event_open. If it fails, skip.
        let config = SchedEventConfig::default(); // sampling_interval = None
        let Ok(mut profiler) = SchedProfiler::new(config) else {
            eprintln!("skipping: SchedProfiler::new failed (likely no perf access)");
            return;
        };
        let mut meta = Vec::new();
        profiler.segment_metadata(&mut meta);

        let interval = meta
            .iter()
            .find(|(k, _)| k == "sched.profile.sample_interval")
            .expect("metadata must contain sched.profile.sample_interval");
        assert_eq!(
            interval.1, "1",
            "effective default interval must be 1, got '{}'",
            interval.1
        );

        // Verify emit-once semantics
        let mut meta2 = Vec::new();
        profiler.segment_metadata(&mut meta2);
        assert!(meta2.is_empty(), "metadata should not re-emit");
    }

    /// SchedProfiler reports the user-configured interval when explicitly set.
    #[test]
    fn sched_profiler_metadata_reports_explicit_interval() {
        let config = SchedEventConfig::default().sampling_interval(5);
        let Ok(mut profiler) = SchedProfiler::new(config) else {
            eprintln!("skipping: SchedProfiler::new failed (likely no perf access)");
            return;
        };
        let mut meta = Vec::new();
        profiler.segment_metadata(&mut meta);

        let interval = meta
            .iter()
            .find(|(k, _)| k == "sched.profile.sample_interval")
            .expect("metadata must contain sched.profile.sample_interval");
        assert_eq!(
            interval.1, "5",
            "explicit interval must be reported, got '{}'",
            interval.1
        );
    }

    /// When the ctimer backend is active, the effective event source must always
    /// be reported as `sw_cpu_clock`, regardless of the originally requested
    /// EventSource. ctimer uses CLOCK_THREAD_CPUTIME_ID which is a CPU clock.
    #[test]
    fn ctimer_always_reports_cpu_clock_event_source() {
        let _ctimer = ctimer_state_lock();
        // Use the explicit Ctimer backend with a non-default event source to
        // verify the override works.
        let config =
            CpuProfilingConfig::with_ctimer_backend().event_source(EventSource::HwCpuCycles); // would be "hw_cpu_cycles" if not overridden
        let Ok(mut profiler) = CpuProfiler::start(config) else {
            eprintln!("skipping: CpuProfiler::start(Ctimer) failed");
            return;
        };
        let mut meta = Vec::new();
        profiler.segment_metadata(&mut meta);

        let backend = meta
            .iter()
            .find(|(k, _)| k == "cpu.profile.backend")
            .expect("metadata must contain cpu.profile.backend");
        assert_eq!(
            backend.1, "ctimer",
            "explicit ctimer backend must report 'ctimer'"
        );

        let event_source = meta
            .iter()
            .find(|(k, _)| k == "cpu.profile.event_source")
            .expect("metadata must contain cpu.profile.event_source");
        assert_eq!(
            event_source.1, "sw_cpu_clock",
            "ctimer backend must always report 'sw_cpu_clock' as event source, got '{}'",
            event_source.1
        );
    }
}
