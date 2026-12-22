# Memory Profiling

## Overview

Add sampled allocation profiling to dial9. A `Dial9Allocator<A>` wraps any
`GlobalAlloc` (default `System`) and emits `AllocEvent` / `FreeEvent` events
into the trace on sampled allocations. Stacks are captured via the frame
pointer unwinder already used for CPU profiling. The viewer and analysis
toolkit gain allocation flamegraphs, per-task allocation totals, and leak
detection.

The hot path on the allocating thread is **bare bones**: sample decision,
stack capture, push a fixed-size POD record into a process-global lock-free
queue. A dedicated **consolidator thread** drains the queue and turns each
record into the corresponding trace event. This keeps the allocator hook
allocator-quiet by construction and lets the consolidator use ordinary
`HashMap`/encoder machinery without re-entering the hook.

The design mirrors jemalloc's and Go's allocation profilers: **geometric
(Poisson) sampling** keyed on allocation size. The expected sampling rate
is 1 sample per N bytes allocated, regardless of object size distribution.
This gives unbiased size-weighted profiles at bounded overhead.

**Why not delegate to jemalloc's built-in profiling?** Our wrapper works
with *any* `GlobalAlloc` (system, jemalloc, mimalloc), integrates directly
into the dial9 trace (same timeline, same viewer, same task attribution),
and reuses the existing frame-pointer unwinder. Tradeoff: no access to
allocator internals (bin sizes, arena stats) — for that, use jemalloc's
`prof` directly.

## Goals

- Always-on in production, with sub-1% overhead at default sampling rates.
- Works with any `GlobalAlloc` (system, jemalloc, mimalloc, etc.) via a
  zero-cost wrapper.
- Stacks tied to the worker thread + task that performed the allocation, so
  allocation hot paths can be attributed to specific tasks or poll ranges.
- Optional live-set tracking for leak detection. Off by default — it
  adds an extra ring push per dealloc and a per-sample lookup on the
  consolidator side.
- No symbolication on the hot path. Addresses flow through the existing
  background `SymbolizeProcessor`.
- **Install-once, captured handle.** `MemoryProfiler::install(handle)`
  sets a process-global static that the allocator reads. The captured
  handle routes all sampled events through the central recorder.
- **Instruments all threads**, not just tokio workers — allocations on
  tokio workers, blocking pool, user OS threads, and library-spawned
  threads are all recorded identically.
- **Viewer and analysis toolkit support.** Allocation flamegraphs,
  per-task allocation totals, and leak detection views ship alongside
  the backend instrumentation.

## Non-goals

- Tracking every allocation. We sample.
- Replacing heaptrack / valgrind. Those record every allocation and are
  fine for dev-time analysis. Dial9 is for production, always-on.
- Detecting use-after-free, double-free, or other memory safety bugs.
  That's what Miri and ASAN are for.
- **Inspecting memory contents.** We record size, address, and stack —
  never the bytes stored in the allocation. No PII/secret leakage risk.
- **Cryptographic randomness.** The per-thread RNG is a fast PRNG
  (SplitMix64) seeded from a user-supplied or random seed. It is not
  cryptographically secure and doesn't need to be.
- Tracking stack allocations or `mmap`-backed memory outside the
  allocator. **Evolution path:** once the core allocator profiling is
  stable, we can add `mmap`/`munmap` interception to cover large
  anonymous mappings that bypass the allocator.

---

## 1. Geometric sampling

Per-thread byte counter `next_sample_bytes`. On every allocation of size
`s`:

```rust
fn on_alloc(size: usize) {
    // i64: must be signed — subtracting a large `size` from a small
    // remaining counter saturates at i64::MIN rather than wrapping.
    let remaining = next_sample_bytes.get().saturating_sub(size as i64);
    if remaining > 0 {
        next_sample_bytes.set(remaining);
        return;               // fast path: one sub, one branch, done
    }

    // Sampled. Draw a fresh gap to the next sample. We deliberately do
    // NOT loop to "consume" the deficit when one allocation overshoots
    // by more than one draw's worth — see "Why a single fresh draw"
    // below.
    next_sample_bytes.set(next_gap(rng, sample_rate_bytes));

    record_sample(size, capture_stack());
}

fn next_gap(rng: &mut SplitMix64, sample_rate_bytes: u64) -> i64 {
    // `sample_rate_bytes == 1` is the magic "sample every allocation"
    // mode: returning 0 makes the next decision (`counter - size`) go
    // ≤ 0 for any positive `size`, triggering a sample without
    // consulting the PRNG. Avoids ~63% per-alloc sampling at
    // `size = 1, rate = 1` due to the exponential's variance around
    // its mean. `0` is rejected at config build time, so this branch
    // only ever sees values `>= 1`.
    if sample_rate_bytes == 1 {
        return 0;
    }
    rng.draw_exponential(sample_rate_bytes) as i64
}
```

Two important details:

- `remaining` must be `i64` (signed). Subtracting `usize` from `usize`
  and comparing to zero invites wraparound bugs.
- `sample_rate_bytes == 1` is the magic "sample every allocation"
  short-circuit. The PRNG is bypassed; every call to the allocator is
  recorded. Matches user intuition: a rate of "1 byte between samples"
  means every byte is sampled, which for any allocation ≥ 1 byte means
  every allocation samples. `0` is rejected at config build time
  because it is ambiguous (sample everything? sample nothing?) — pass
  `1` for the explicit "sample everything" mode.

### Why a single fresh draw (no redraw loop)

A naive implementation handles the "sampled" branch by looping:

```rust
let mut next = remaining;       // negative for huge alloc + tiny rate
while next <= 0 {
    next += draw_exponential(sample_rate_bytes);
}
```

This is the textbook way to keep Poisson-process semantics: each draw is
a gap to the next event, so when an allocation spans multiple events the
PRNG must advance by the right number of draws.

But it's a footgun. With `sample_rate_bytes = 1` and a 1 GiB allocation,
`next ≈ -1e9` and the loop calls `draw_exponential` ~1 billion times —
~10 seconds inside the allocator hook holding the TLS RefCell.

We don't need it. Each `RawAlloc` carries its own `size` field, so
downstream rate estimators weight samples by the bytes they represent.
The number of samples emitted per allocation is capped at one regardless
of how the counter is replenished. By the strong law of large numbers, a
single fresh draw on each sample produces the same long-run sampling
probability per allocation — `1 - exp(-size / mean)` — as the looping
variant. The `next_gap` helper makes this explicit and preserves the
single-allocation worst case at O(1) PRNG work.

Default `sample_rate_bytes = 512 KiB`. At that rate, a service doing 1 GB/s
of allocation generates ~2000 samples/sec — plenty of signal, trivial
overhead.

### RNG

**Per-thread RNG in TLS, not process-global.** A shared `AtomicU64` would
force a read-modify-write across threads on every allocation; TLS gives
each thread its own state with a plain load/store.

**Reuse `dial9_core::sampling::SplitMix64` and `draw_exponential`** (shared
with the CPU/task-dump samplers). The shape is identical — only the unit
changes (`bytes` instead of `nanoseconds`). API:

```rust
// dial9-core/src/sampling.rs
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self;
    pub fn next_u64(&mut self) -> u64;
    /// Draw from exponential distribution with the given mean.
    /// Always returns at least 1 to avoid immediate re-trigger.
    pub fn draw_exponential(&mut self, mean: u64) -> i64;
}
```

Memory profiling stores per-thread state in TLS:

```rust
thread_local! {
    static SAMPLE_STATE: Cell<SamplingState> = Cell::new(
        SamplingState::new(global_seed().wrapping_add(thread_nonce()))
    );
}

struct SamplingState {
    next_sample_bytes: i64,
    rng: SplitMix64,
}
```

Each thread seeds its state lazily on first sample from a shared
install-time seed mixed with a per-thread nonce (e.g.
`ThreadId::as_u64()` or a counter), so the stream is deterministic
given `rng_seed` and reproducible across runs for tests.

Short-lived threads that never sample pay zero: `thread_local!`
initializers don't run until the first access.

### Why geometric over alternatives

Unbiased estimates of total bytes allocated per call site. Reservoir
sampling biases against allocations that occur late in a program's
lifetime. Fixed N-of-every-M biases against large objects that get
undersampled. Per-byte Bernoulli sampling via the geometric/exponential
trick gives the lowest variance estimator of the simple strategies.

### Estimating totals from samples

> **Read this before consuming `AllocEvent.size`.** The raw `size` field
> on a sampled event is the bytes of *that one* allocation, not a
> scaled estimate. Summing raw sizes will undercount allocations
> dominated by small objects, often dramatically (orders of magnitude
> for tiny allocations).

Each sampled allocation of size `s` survives Poisson sampling with
probability:

```
P(sample | size = s) = 1 - exp(-s / R)
```

where `R` is `sample_rate_bytes`. The Horvitz–Thompson estimator
weights each sample by the inverse of its sampling probability. To
recover the total bytes allocated through a code path:

```
total_bytes ≈ Σ over sampled events  s_i / (1 - exp(-s_i / R))
```

To recover the total *count* of allocations:

```
total_count ≈ Σ over sampled events       1 / (1 - exp(-s_i / R))
```

#### Two regimes, one formula

The same formula handles both extremes correctly:

| Allocation size | `1 - exp(-s/R)` | Per-sample byte weight |
|-----------------|-----------------|--------------------------|
| `s << R` (tiny) | `≈ s / R`       | `s / (s/R) = R`          |
| `s ≈ R`         | `≈ 0.63`        | `s / 0.63 ≈ 1.58 s`      |
| `s >> R` (huge) | `≈ 1`           | `s / 1 = s`              |

So a tiny sample contributes one full `R` worth of bytes to the
estimate; a huge sample contributes its actual size.

#### Worked example

At `sample_rate_bytes = 512` and `total_allocated = 1 MiB` (= 1 048 576 B),
the same total can be reached via radically different size
distributions and the unbiased estimator recovers ~1 MiB in every case
(figures from `unbiased_estimator_recovers_total_bytes_across_strategies`):

| Strategy             | # allocs | # samples | Σ raw sizes | HT estimate | Rel. error |
|----------------------|----------|-----------|-------------|-------------|------------|
| 1 B × 1 048 576      | 1 048 576 | 2 040     | 2 040 B     | 1 045 500 B | 0.29% |
| 64 B × 16 384        | 16 384   | 1 919     | 122 816 B   | 1 045 215 B | 0.32% |
| 1 024 B × 1 024      | 1 024    | 890       | 911 360 B   | 1 054 004 B | 0.52% |
| 64 KiB × 16          | 16       | 16        | 1 048 576 B | 1 048 576 B | 0.00% |
| 1 MiB × 1            | 1        | 1         | 1 048 576 B | 1 048 576 B | 0.00% |

The naive **`Σ raw sizes`** column varies from 2 KiB to 1 MiB across
strategies — three orders of magnitude — even though every strategy
allocated the same 1 MiB total. Always apply the inverse-probability
weight before aggregating.

#### Aggregation order matters

When grouping by call site / task / type, **weight each sample
individually before summing**:

```
# CORRECT — unbiased:
for sample in stack_group:
    weight = 1.0 / (1.0 - exp(-sample.size / R))
    total_bytes += sample.size * weight

# WRONG — sum-then-unbias under-reports small-object stacks:
raw_sum = sum(sample.size for sample in stack_group)
mean_size = raw_sum / len(stack_group)
weight = 1.0 / (1.0 - exp(-mean_size / R))
total_bytes = raw_sum * weight  # ← biased
```

The right-hand version uses the group's *mean* size as if every
allocation in the group were that size; for skewed distributions this
can be off by orders of magnitude.

#### Where `R` comes from

`sample_rate_bytes` is set at install time on `MemoryProfilingConfig`
and is written into segment metadata as `memory.sample_rate_bytes`.
Analysis tooling reads it from `TraceReader::segment_metadata` (Rust)
or `trace.segmentMetadata` (JS). For traces recorded before this
field was added, fall back to the deployment's configured rate or the
default (512 KiB).

Always pull `R` from segment metadata rather than a build-time
constant — the default may change and operators may override it per
deployment.

#### `sample_rate_bytes == 1` ("sample every allocation")

In this magic mode every alloc is in the trace (`0` is rejected at
config build time, so the only way to get this behaviour is by
explicitly passing `1`). The raw `size` field is already the truth:
the HT formula still gives the right answer
(`exp(-s/1) ≈ 0` for any positive `s`, so the weight is ~1), but you
can short-circuit and just sum: `total_bytes = Σ s_i`,
`total_count = number of samples`.

---

## 2. Stack capture

The memory profiler uses the existing `Unwinder` (from
`dial9-perf-self-profile`) for stack capture. Key properties:

- **No allocations.** Captures into an on-stack `[u64; 128]` buffer.
- **Safe against corrupted frame chains** via the `safe_load` SIGSEGV
  handler (installed once at startup). Frame 0 is derived the same way as
  every later frame — `Unwinder::capture` never raw-dereferences a live
  register value — so a missing frame pointer degrades a capture to
  near-empty rather than risking a segfault.
- **~5 ns per frame, ~110 ns for a 20-frame walk** on x86_64. Add
  ~50–200 ns in production for cold caches; faulting frames that hit
  the SIGSEGV safe-load path cost ~1–5 µs for the single faulting
  frame.
- **Requires frame pointers** (`-C force-frame-pointers=yes`), checked by a
  self-test at install time. `MemoryProfiler::install()` returns
  `InstallError::MissingFramePointers` rather than installing a profiler
  that would produce useless allocation stacks.

`MemoryProfiler::install()` calls `Unwinder::install()`, runs that
self-test, and stores the returned handle. The hook accesses it via the
process-global `MemoryProfilerInner`:

```rust
// 128 frames × 8 B = 1 KiB stack buffer. Rust async call stacks
// routinely exceed 40 frames, so 128 gives comfortable headroom.
let mut frames = [0u64; 128];
let n = inner.unwinder.capture(&mut frames);
```

**Known limitation:** Applications that install their own SIGSEGV handler
after dial9 initialization may break the unwinder's fault tolerance.

---

## 3. Events

### `AllocEvent`

```rust
#[derive(TraceEvent)]
struct AllocEvent {
    #[traceevent(timestamp)]
    timestamp_ns: u64,
    /// OS thread ID. Matches CpuSample.tid.
    tid: u32,
    /// Allocation size in bytes.
    size: u64,
    /// Returned pointer. Only meaningful when liveset tracking is on —
    /// otherwise 0. Field always present so the schema is stable.
    addr: u64,
    /// Stack at the allocation site.
    stack: InternedStackFrames,
}
```

**Sampling rate in metadata, not per-event.** The sample rate is
immutable for the life of a trace file and is written into
`SegmentMetadata`:

```
SegmentMetadata["memory_profile.sample_rate_bytes"] = "524288"
```

The analysis toolkit reads `sample_rate_bytes` from segment metadata
and applies it uniformly to every `AllocEvent` when computing unbiased
byte totals. If we later want a `set_sample_rate_bytes` API, it will
atomically update the rate and force a segment rotation so the new
segment's metadata carries the new rate.

**Why explicit `tid`?** A trace can contain allocations from threads
that aren't inside a poll — blocking-pool workers, user-spawned OS
threads, early-boot allocations. `CpuSample` already carries `tid` for
the same reason; alloc events and CPU samples join cleanly on thread.

We **don't** carry a `worker_id`: when the alloc happens on a tokio
worker, the worker's identity is recoverable by joining `tid` to the
most recent `WorkerUnparkEvent.tid` ≤ `AllocEvent.timestamp_ns`. This
keeps the allocator hook decoupled from tokio runtime state.

> **Pre-requisite**: `WorkerParkEvent` / `WorkerUnparkEvent` must
> include `tid`. That's a small additive change to those event schemas.

### `FreeEvent` (liveset only)

```rust
#[derive(TraceEvent)]
struct FreeEvent {
    #[traceevent(timestamp)]
    timestamp_ns: u64,
    /// OS thread ID of the thread that ran the dealloc.
    tid: u32,
    /// Pointer that was freed. Matches a previously-seen `AllocEvent.addr`.
    addr: u64,
    /// Size of the allocation being freed.
    size: u64,
    /// Monotonic-ns timestamp of the original `AllocEvent`.
    alloc_timestamp_ns: u64,
}
```

**Why denormalize `size` and `alloc_timestamp_ns`?** `RotatingWriter`
evicts old segments. A long-lived allocation will have its `AllocEvent`
in a segment that has been evicted by the time its `FreeEvent` is
written. Denormalizing keeps `FreeEvent` self-sufficient for
net-bytes-freed and generational leak analysis across rotation.

We do **not** denormalize the allocation stack onto `FreeEvent`:
storing the full stack in every liveset entry would bloat the liveset
~8× and that memory is paid while the allocation is live.

### `realloc` handling

**Follow jemalloc's approach.** Treat `realloc(p, n_bytes)` as:
1. `dealloc(p, old_layout)` — may emit `FreeEvent` if `p` was sampled.
2. `alloc(new_layout)` — fresh sampling decision, may emit `AllocEvent`.

In-place realloc (pointer unchanged) still goes through the same flow.
Timestamps disambiguate the free-then-alloc of the same address.

### Worker / task attribution

Both events carry an implicit task_id via the shared `PollStart` context.
Every alloc inside a poll falls between that worker's most recent
`PollStart` and the matching `PollEnd`. The analysis toolkit already uses
this range-matching for CPU samples.

Allocations outside any poll carry only `tid` and get no task
attribution. The viewer shows these in a "blocking" or "unknown" lane.

---

## 4. `Dial9Allocator<A>`

Generic wrapper, default `A = System`:

```rust
pub struct Dial9Allocator<A = std::alloc::System>(A);

impl Dial9Allocator {
    pub const fn system() -> Self { Self(std::alloc::System) }
}

impl<A: GlobalAlloc> Dial9Allocator<A> {
    pub const fn new(inner: A) -> Self { Self(inner) }
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for Dial9Allocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.0.alloc(layout) };
        if !ptr.is_null() {
            hook::on_alloc(ptr, layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        hook::on_dealloc(ptr, layout.size());
        unsafe { self.0.dealloc(ptr, layout) };
    }

    unsafe fn realloc(
        &self, ptr: *mut u8, old_layout: Layout, new_size: usize
    ) -> *mut u8 {
        let new_ptr = unsafe { self.0.realloc(ptr, old_layout, new_size) };
        if !new_ptr.is_null() {
            // Only record the free-of-old after confirming realloc
            // succeeded. If realloc returns null, the old pointer is
            // still live and must not be recorded as freed.
            hook::on_dealloc(ptr, old_layout.size());
            hook::on_alloc(new_ptr, new_size);
        }
        new_ptr
    }
}
```

User code:

```rust
// Common case: system allocator.
#[global_allocator]
static ALLOC: Dial9Allocator = Dial9Allocator::system();

// Wrapping a custom allocator:
#[global_allocator]
static ALLOC: Dial9Allocator<tikv_jemallocator::Jemalloc> =
    Dial9Allocator::new(tikv_jemallocator::Jemalloc);
```

The wrapper is zero-cost when memory profiling isn't installed (see §6).

---

## 5. Ring-buffer architecture

The allocator hook does the **bare minimum** on the allocating thread —
sampling decision, stack capture, push a fixed-size POD record into a
lock-free queue. The existing **flush thread** (which already drains
`CpuProfiler` and `SchedProfiler`) picks up the memory profiler as
another `Source` and turns each record into the corresponding trace event.

**Why a ring buffer?** Everything an allocator hook touches must be
allocator-quiet. Encoders allocate. Concurrent hashmaps allocate.
`tracing::warn!` allocates. Each of those becomes a potential deadlock
or infinite recursion when run from inside `GlobalAlloc::alloc`. The
reentrancy concerns are trickier than they appear — TLS destruction
ordering, lock re-entry from encoder allocations, and epoch-reclamation
panics in concurrent data structures all create subtle hazards. A
ring-buffer hand-off eliminates the entire class by construction: the
hook never holds a lock, never calls into data structures with their own
TLS, and never grows a collection.

### Two queues

The design uses **two separate `ArrayQueue`s**:

1. **Alloc queue** — `ArrayQueue<RawAlloc>`, 4096 slots × ~520 B ≈ 2.1 MiB.
   Receives sampled allocations (large records with full stack frames).
2. **Free queue** — `ArrayQueue<RawFree>`, 32K slots × 24 B ≈ 768 KiB.
   Receives dealloc notifications (small records: addr + tid + timestamp).
   Only active when liveset tracking is on.

The size asymmetry reflects the traffic pattern: allocs are rare (sampled,
~2K/sec at default rate) but large (carry stack frames); frees are frequent
(every dealloc of a sampled pointer) but tiny.

### What the allocator hook does

1. Load process-global `OnceLock<MemoryProfilerState>`. Return early if unset.
2. Subtract `size` from the per-thread `next_sample_bytes` counter (~1 ns).
3. **Unsampled (~99.9% of allocs):** return.
4. **Sampled:**
   - `Unwinder::capture(&mut frames)` into an on-stack `[u64; 128]` (~110 ns).
   - Build a `RawAlloc { tid, size, ts_ns, addr, frames, frame_count }` on
     the stack.
   - `alloc_queue.push(sample)` — lock-free MPMC push (~10–30 ns uncontended).
   - On queue full: increment a dropped-samples counter, continue.

For deallocs (liveset on):
- Push `RawFree { tid, addr, ts_ns }` to the free queue (~9 ns uncontended).

No mutex. No encoder. No hashmap. No `Vec::with_capacity`.

### Consolidator (flush thread)

The flush thread drains both queues every 5 ms via the `Source` trait.
**Drain order: merge by timestamp** — peek both queues, pop whichever has
the older timestamp, repeat. This handles in-place realloc correctly
(free-of-old at T₁ must be processed before alloc-of-new at T₂ for the
same address).

For each `RawAlloc`:
1. Intern the stack via the flush thread's `ThreadLocalEncoder`.
2. Encode an `AllocEvent` into the trace.
3. If liveset is on, insert into the consolidator's `HashMap<usize, LivesetEntry>`.

For each `RawFree`:
1. Look up `addr` in the liveset `HashMap`. Hit → emit `FreeEvent`. Miss → ignore.

### Why `crossbeam_queue::ArrayQueue`

- Producers come from arbitrary threads. A per-thread SPSC ring would
  require per-thread setup that itself allocates.
- `ArrayQueue` is wait-free for `push` (CAS on a single tail slot index)
  and the workspace already depends on `crossbeam-queue`.
- At default 512 KiB sample rate and 1 GB/s allocation, the system pushes
  ~2K samples/sec — invisible contention even on 32 cores.

### Reentrancy

The flush thread's own allocations (interning stacks, growing the
encoder's hashmaps, inserting into the liveset) *do* trigger the hook.
This is fine and intentional:

- The hook on the flush thread does the same sampling decision as any
  other thread (~1 in 8000 allocs at default rate).
- Sampled allocations push a `RawAlloc` into the ring — the push is
  allocator-quiet, so it can't cascade.
- dial9's own allocation pressure shows up in the trace. If the profiler
  itself generates noticeable traffic, that's information we want. Filter
  `dial9_tokio_telemetry::*` frames at analysis time if needed.

**Geometric self-sampling is bounded.** The flush thread drains N samples,
encoding them does ~kN allocations, ~kN/8000 trip the sampler, producing
k²N/8000² second-order self-samples. The geometric series converges fast;
steady-state self-pollution is ~0.01% of trace events.

**Same-thread reentrancy from `scc`.** When the liveset is on, the
allocator hook calls into `scc::HashMap` (`upsert`/`remove`) which can
in turn allocate (bucket resizes) or free (epoch-reclamation of retired
buckets). Those re-enter the same hook on the same thread. Both
`on_alloc` and `on_dealloc` defend against this with a per-thread
`SAMPLE_STATE` `RefCell` borrow taken across the whole liveset
operation: a re-entrant call sees the borrow already held, gets `Err`
from `try_borrow_mut`, and silently skips. This makes a same-thread
deadlock between an outer `entry`'s bucket write lock and a re-entrant
`entry` on the same bucket impossible. The shutdown-drain branch of
`on_dealloc` deliberately sits *outside* this guard — it never touches
`scc`/`sdd` and `SAMPLE_STATE`'s `LocalKey` may already be destroyed
late in TLS teardown, so a guarded `try_with` would silently drop the
dying thread's flagged free.

**Allocation during stack capture.** `Unwinder::capture()` never allocates —
it uses only the on-stack `[u64; 128]` buffer and the allocation-free
frame-pointer unwinder.

**Early-boot allocations.** Before `MemoryProfiler::install()`, the
`OnceLock` is unset and the hook returns early (~1 ns overhead).

---

## 6. Configuration — static install, captured handle

`MemoryProfiler::install()` sets a process-global static that the
`Dial9Allocator` reads on every allocation. Installation happens
**exactly once per process** and takes a `TelemetryHandle` captured
at install time.

### Shape

```rust
use dial9_tokio_telemetry::memory_profiling::{
    Dial9Allocator, MemoryProfiler,
};

#[global_allocator]
static ALLOC: Dial9Allocator = Dial9Allocator::system();

fn main() {
    let guard = TelemetryCore::builder()
        .writer(writer)
        .trace_path("/tmp/trace.bin")
        .build()?;
    guard.enable();

    // Memory profile timestamps always come from `clock_monotonic_ns()`
    // (~25 ns vDSO call per sampled allocation). Globally monotonic, so
    // cross-thread comparisons in the liveset's shutdown-drain race
    // detector (§7) are sound.
    let _mem = MemoryProfiler::builder()
        .sample_rate_bytes(512 * 1024)
        .track_liveset(true)
        .install(guard.handle())?;

    let (rt, _) = guard.trace_runtime("main").build(rt_builder)?;
    rt.block_on(async { /* ... */ });
}
```

Between the global allocator static and `install()`, every allocation
takes the unset-`OnceLock` fast path: one `Acquire` load + null check
(~1 ns), not set → skip.

### Why capture the handle

There's one global allocator, allocations come from everywhere, and we
want *all* of them to land in the same trace. A single captured handle
achieves that — no `TelemetryHandle::current()` TLS lookup on the hot
path.

### `MemoryProfiler::install()` flow

```rust
static ACTIVE: OnceLock<MemoryProfilerState> = OnceLock::new();

impl MemoryProfiler {
    pub fn install(
        self,
        handle: TelemetryHandle,
    ) -> Result<MemoryProfilerGuard, InstallError> {
        let unwinder = Unwinder::install().map_err(InstallError::Unwinder)?;
        let alloc_ring = Arc::new(ArrayQueue::new(self.config.ring_capacity));
        let free_ring = Arc::new(ArrayQueue::new(self.config.ring_capacity * 8));

        let state = MemoryProfilerState {
            unwinder,
            config: self.config.clone(),
            alloc_ring: alloc_ring.clone(),
            free_ring: free_ring.clone(),
        };

        ACTIVE
            .set(state)
            .map_err(|_| InstallError::AlreadyInstalled)?;

        handle.register_source(MemoryProfileSource {
            alloc_ring,
            free_ring,
            liveset: self.config.track_liveset.then(HashMap::new),
        });

        Ok(MemoryProfilerGuard { _private: () })
    }
}
```

The state lives in `OnceLock` and is never reclaimed — in-flight hook
calls may be reading it at any moment on any thread. Cost is ~100 bytes
plus the ring allocations. The `OnceLock` encodes the "write once, read
many, never reclaim" invariant in the type system.

If `install()` is called with a disabled handle, the `OnceLock` is not
set — no wasted sampling work.

### Hot path

```rust
fn alloc(&self, layout: Layout) -> *mut u8 {
    let ptr = unsafe { self.0.alloc(layout) };
    if !ptr.is_null() {
        if let Some(state) = ACTIVE.get() {
            hook::on_alloc(state, ptr, layout.size());
        }
    }
    ptr
}
```

### `MemoryProfilingConfig`

```rust
#[derive(Debug, Clone)]
pub struct MemoryProfilingConfig {
    sample_rate_bytes: u64,                 // default 512 KiB
    track_liveset: bool,                    // default false
    max_liveset_entries: Option<usize>,     // default None (unbounded)
    rng_seed: Option<u64>,                  // test-only deterministic seeding
    ring_capacity: usize,                   // default 4096 slots
}
```

Memory profile events always carry `clock_monotonic_ns()` timestamps —
~25 ns vDSO call, globally monotonic across threads. There is no
opt-out: the `timestamp_mode` knob and `TimestampMode` enum that earlier
revisions exposed have been removed. The cost (~25 ns × ~2K
samples/sec = ~50 µs/sec at default rate) is dominated by the stack
capture in the same critical section, and per-thread monotonic
alternatives leak into a soundness hole in the liveset's shutdown-drain
race detector (§7).

Built via `#[bon::builder]` as with other dial9 configs.

### Graceful shutdown

On graceful shutdown, the flush thread runs one final drain cycle.
For applications that need the absolute last batch of events on disk:

```rust
guard.handle().flush_memory_profile()?;  // synchronous drain
guard.graceful_shutdown(Duration::from_secs(5))?;
```

---

## 7. Liveset tracking

When `track_liveset = true`, the **producer-side liveset** maintains a
concurrent `scc::HashMap<u64, (u64, u64)>` mapping each sampled
allocation address to its `(size, timestamp_ns)`, wrapped in `Liveset`
together with the free-path filter described below:

```rust
// Shared across all producer threads via Arc. Only present when
// track_liveset is true; None otherwise (zero overhead).
liveset: Option<Arc<Liveset>>
```

### Producer-side filtering

On every `alloc` that fires the sampler, the hook inserts the address into
the liveset. On every `dealloc`, the hook checks whether the address is in
the liveset:

- **Hit:** remove the entry, push a `RawFree` with denormalized `size` and
  `alloc_ts_ns` into the free queue. The consolidator emits `FreeEvent`
  directly — no second lookup needed.
- **Miss (~99.9% of deallocs):** the address was never sampled. No queue
  push, no contention. This is the key performance win: the old design
  pushed every dealloc into the free queue and filtered on the consolidator,
  causing ~84% CPU in the profiler under contention.

A map lookup still costs tens of nanoseconds on a miss: `scc` pins an epoch
guard (a full memory barrier) before it hashes and scans a bucket. So a 64 KiB
counting filter sits in front of the map (`liveset.rs`). Each one-byte slot
is incremented before an insert and decremented after a removal, so it never
counts fewer than the entries whose address hashes to it; a slot that reaches
255 stays set. A zero slot proves the address has no entry, so the free returns
after the shutdown check and one relaxed load, before any `scc` access. A
nonzero slot falls through to the lookup above. `realloc` checks the old
pointer the same way. The shutdown check stays first: it is what registers
the teardown guard (see the init-order invariant below).

**Why a locking map.** The map was an `scc::HashIndex` until the filter
landed. `HashIndex` lookups are lock-free because a removed entry keeps its
slot until the `sdd` epoch has advanced past the removal (`scc` 3.9.2-3.9.6,
which a consumer can resolve within the `3.8.4` requirement, wait until the
whole bucket has gone three epoch advances with no removal). The epoch only
advances as threads drop guards, and once the filter let most frees skip the
map, few threads dropped guards: in a workload shaped like a production
service's, with eight busy workers, the epoch advanced about five times a
second while each bucket saw a removal every few milliseconds. No slot was
ever reclaimed, every sampled allocation added to its bucket's overflow
chain, and every insert and filter false positive walked the whole chain.
`scc::HashMap` frees a slot as soon as its entry is removed and unlinks an
emptied overflow link at once, so a chain only ever holds live entries,
whatever the epoch does; only the memory of an unlinked link or a
resized-away array waits for the epoch. `take` and `insert` take the bucket's
exclusive lock and `peek` a shared one; only sampled frees and filter false
positives reach the map. The map also keeps a minimum capacity, so emptying
it does not retire its bucket array to the epoch either.

### OPT_OUT TLS sentinel

`scc` (via `sdd`) uses TLS internally. If the allocator hook is called
during thread teardown after `sdd`'s TLS slot has been destroyed, the `scc`
operation would panic. The **OPT_OUT sentinel** eliminates this without
`catch_unwind`:

```rust
thread_local! {
    static IS_SHUTTING_DOWN: Cell<bool> = const { Cell::new(false) };
    static LIFETIME_GUARD: Lifetime = {
        IS_SHUTTING_DOWN.with(|c| c.set(true));
        hook::with_sampling_disabled(|| drop(scc::Guard::new()));
        IS_SHUTTING_DOWN.with(|c| c.set(false));
        Lifetime
    };
}
// Lifetime::drop sets IS_SHUTTING_DOWN = true.
// check_shutdown() reads IS_SHUTTING_DOWN; if true, bails out.
```

The first hook entry initializes `sdd`'s collector before registering
`LIFETIME_GUARD`. Our guard therefore drops *before* `sdd`'s destructor runs,
so hooks invoked while `sdd` frees its own collector also see the shutdown
flag. Collector initialization temporarily disables liveset access to prevent
recursive initialization through allocator hooks. It also holds the sampling
reentrancy guard so collector storage cannot produce an allocation event
without a liveset entry, including when a thread's first hook is a free.
Subsequent calls only read TLS; the steady-state cost is ~1 ns (one TLS Cell
read + branch).

**Init-order invariant.** Every code path that touches the liveset must
call `check_shutdown()` first on every entry — that's what eagerly
initialises `sdd` and registers `LIFETIME_GUARD` in the required order.
Skipping the check during teardown could access a destroyed collector.

### Stale-entry handling on `on_alloc`

Address space is recycled by the OS allocator, so a stale entry can be in
the map when `on_alloc` inserts, in two cases:

1. **Shutdown skip** (see "Shutdown drain" below): the matching dealloc
   pushed a flagged `RawFree` and the consolidator hasn't drained yet, OR
   the race-check on the consolidator detected an overlap and left the
   entry in place.
2. **Queue overflow:** the matching dealloc's `RawFree` was dropped because
   the free queue was full (`MemoryProfileOverflowEvent` was emitted).

Without explicit handling, the new allocation's `(size, ts_ns)` would be
silently dropped and a future `FreeEvent` would carry the *old*
allocation's data — a hard-to-detect correctness bug.

`Liveset::insert` uses `upsert_sync`, which overwrites a stale entry
atomically inside the bucket lock and returns it, so the filter can give back
the stale entry's count. Unlike a remove followed by an insert, this leaves no
window in which the address is absent: a concurrent lookup sees the old
`(size, ts_ns)` or the new one, never `None`.

### Shutdown drain (consolidator-side cleanup)

The OPT_OUT sentinel forbids the *producer* from touching the liveset
during teardown, but the *consolidator* runs on a different thread with
its own healthy `sdd` TLS. We exploit this asymmetry to recover the dying
thread's `FreeEvent`s and bound liveset growth across thread churn.

Protocol:

1. **Producer (dying thread, `on_dealloc`):** when `check_shutdown()`
   returns `true`, push a flagged record and bail:
   ```rust
   inner.rings.push_free(RawFree {
       tid, addr, ts_ns: stamp(...),
       size: 0, alloc_ts_ns: 0,   // placeholders
       shutdown: true,
   });
   ```
   The push is allocation-free and only touches the queue's CAS
   tail-slot — no `scc`, no `sdd`.

2. **Consolidator (`MemoryProfileSource::handle_free`):** for shutdown-
   flagged frees, do the lookup here:
   ```rust
   // Sampling is suppressed across the lookup, as in the hooks: a map read
   // can help a rehash that allocates under a bucket lock.
   let mut found = None;
   with_sampling_disabled(|| {
       found = liveset.peek(f.addr);
       if let Some((_, alloc_ts_ns)) = found && alloc_ts_ns < f.ts_ns {
           liveset.remove(f.addr);
       }
   });
   let Some((size, alloc_ts_ns)) = found else {
       return; // already cleaned, or never sampled
   };
   if alloc_ts_ns >= f.ts_ns {
       return; // race or timestamp tie: leave entry for the new alloc
   }
   enc.encode(&FreeEvent { ts_ns: f.ts_ns, addr: f.addr, size, alloc_ts_ns, .. });
   ```

3. **Race window.** Between the producer's push (at `f.ts_ns`) and the
   consolidator's drain (~5 ms later), a *live* thread may have freed
   some unrelated sampled alloc at the same address and `on_alloc` may
   have re-keyed the entry to a new allocation. The
   `alloc_ts_ns >= f.ts_ns` check identifies this case: the new
   alloc's `alloc_ts_ns` is greater than or equal to the older shutdown
   push's `ts_ns` because **all memory profile timestamps are
   `clock_monotonic_ns()`** — globally monotonic across threads. The
   `>=` (rather than strict `>`) handles ties: `clock_monotonic_ns()`
   can return the same value on nearby cores, and treating a tie as a
   race conservatively avoids removing a live entry. On race, we leave
   the entry in place; the new alloc's eventual non-shutdown free will
   emit the correct event.

   In the race case we lose the *original* (dying-thread) alloc's
   `FreeEvent` — same outcome as the pre-shutdown-drain design — but we
   avoid emitting a *wrong* `FreeEvent` and avoid removing the new
   alloc's entry.

4. **Why a globally monotonic clock is required.** Earlier revisions
   exposed a `TimestampMode` knob (`ReusePollStart` / `None` /
   `Precise`) so callers could trade timestamp resolution for ~20 ns of
   per-sample overhead. That knob was removed because the cheap modes
   were *unsound* with the liveset on: the shutdown free's `f.ts_ns` is
   sampled on the dying thread while the reusing alloc's `alloc_ts_ns`
   is sampled on a *different* live worker, so per-thread monotonicity
   tells us nothing about the ordering between them, and `ts = 0`
   collapses the race check entirely. With `clock_monotonic_ns()` the
   comparison is sound by construction.

This protocol does NOT require `catch_unwind`, does NOT add cost to the
non-shutdown hot path, and does NOT need a separate background thread —
the existing flush thread does the work as part of its 5-ms cycle.

### Bounded liveset

**Not yet implemented.** The liveset is currently unbounded. A service
that leaks sampled allocations indefinitely will grow the map without
limit. Size is bounded in practice by the live sampled allocation count:
at default 512 KiB sample rate and 10 GiB live heap, expect ~20K entries
(~1.3 MiB).

A planned `max_liveset_entries` config would cap the total count. When
full:
- New `RawAlloc`: still emit `AllocEvent`, skip liveset insert. Emit a
  rate-limited warning event (once per 60s).
- `RawFree`: still lookup (miss on overflow entries). No-op on miss.

Tracked as a follow-up.

### Memory cost

~64 bytes per entry in `scc::HashMap`. At default 512 KiB sample rate
and 1 GiB live heap: ~2K entries → ~128 KiB. At 10 GiB live heap: ~20K
entries → ~1.3 MiB. The free-path filter adds a fixed 64 KiB.

### Performance

| Metric | Old (consolidator-side) | New (producer-side scc) |
|--------|------------------------|------------------------|
| 8-thread ops/s | 1.79 M | 13.9 M |
| Profiler CPU share | 84.2% | 10.6% |
| Unsampled dealloc cost | ~9.3 ns (queue push) | ~20 ns (HashIndex miss) |
| Sampled dealloc cost | ~9.3 ns + consolidator lookup | ~25 ns (peek + remove + push) |

The throughput improvement comes from eliminating 99.9% of queue pushes.
The free-path filter (see Producer-side filtering) later removed the map
miss from most unsampled deallocs, and the map became an `scc::HashMap`.
Single-threaded per-op cost is higher (due to epoch-based reclamation
bookkeeping), but under contention the reduction in CAS retries at the
queue tail dominates.

---

## 8. Overhead budget

Target: <1% at default settings (512 KiB sample rate, no liveset).

**Context:** A single `malloc`/`free` on modern allocators takes ~20-80 ns
uncontended. Our fast-path overhead (~1 ns) is well within the noise.

**Per-allocation fast path (unsampled, ~99.9% of calls):**
- 1 `OnceLock::get()` (Acquire load + null check, ~1 ns)
- 1 subtract + compare on per-thread `next_sample_bytes` (~1 ns)
- Total: **~1.1 ns**

For a service doing 1M allocs/sec: ~1 ms/sec of CPU per core (0.1%).

**Per-sampled allocation (~0.1% of calls):**
- Stack capture: ~110 ns (20 frames warm-cache; ~200–400 ns cold)
- Build `RawAlloc` on stack: ~30 ns
- `ArrayQueue::push`: ~50–100 ns uncontended
- `clock_monotonic_ns()` timestamp: ~25 ns via vDSO
- Total: **~1226 ns** (dominated by stack capture)

At 2K samples/sec: ~2.5 ms/sec of CPU per core (0.25%).

**Dealloc (liveset on):** ~9.3 ns per dealloc uncontended.

### Integration benchmark

The implementation ships with a benchmark exercising the full
`Dial9Allocator → ring → consolidator → trace` pipeline:
- High-frequency small allocations (`Box::new(T)` loops)
- Realloc growth (`Vec::push` loops)
- Mixed sizes across the sample-rate boundary
- Comparison: (no profiler) vs (sampling only) vs (sampling + liveset)

---

## 9. Viewer changes

### Allocation flamegraph

Same UX as CPU flamegraph — click a poll, or shift-drag a time range,
see a flamegraph. Sample value is
`AllocEvent.size * weight_correction(AllocEvent.size, sample_rate)`,
where `sample_rate` is read from `SegmentMetadata`.

### Per-task allocation chart

For each task, total bytes allocated + sampled count. Sort by size;
shows leaky / hot tasks at a glance. Uses the same poll-range join the
viewer already does for `CpuSample`. Allocations with no containing
poll go into an "unassociated" bucket.

### Leak view (liveset only)

Show allocations with no matching free at end-of-trace, grouped by
stack, sorted by total bytes.

---

## 10. Analysis toolkit

Extend `dial9-viewer/skills/analyze.js` with:

- `allocationsByTask()` — groups by task, weighted.
- `topAllocationStacks(n)` — flamegraph-style stack aggregation, unbiased.
- `leakCandidates(minBytes)` — live allocations grouped by stack, above
  a threshold.

New skill doc: `dial9-viewer/skills/memory.md` covering recipes for
common questions ("what allocated the most bytes in this time range?",
"which stacks show the largest retained heap?", etc.).

---

## 11. Testing strategy

`MemoryProfiler::install` publishes a process-global `OnceLock` that is
never reclaimed. Tests that exercise different configurations each need
their own process. Use separate `tests/memory_profiling_*.rs` files —
`cargo nextest` runs each in its own process by default.

### Test categories

1. **Unit tests** (in-crate, no `install()`):
   - Empirical sampling rate matches target within ±10% over ≥10K
     simulated allocs.
   - `draw_exponential` distribution sanity (mean, variance).
   - Deterministic via `rng_seed`.
2. **Integration** (separate `tests/` files):
   - Alloc a known pattern, inspect the trace for expected events and
     approximate counts.
   - Verify `AllocEvent.tid` matches the allocating thread.
   - Verify stacks whose top frame matches the allocation callsite.
3. **Liveset** round-trip:
   - Alloc N, free M, verify liveset.len() == N - M.
   - Verify `FreeEvent.size` and `FreeEvent.alloc_timestamp_ns` match
     the original `AllocEvent`.
4. **Reentrancy:**
   - Record a tracing event whose subscriber allocates; confirm no
     infinite recursion.
5. **Realloc:**
   - Alloc, realloc to larger (in-place and moved), verify free-of-old
     + alloc-of-new per jemalloc rules.
6. **Rotation robustness:**
   - Allocate long-lived buffer, trigger rotation so `AllocEvent` is
     evicted, free the buffer, verify `FreeEvent.size` is non-zero.
7. **Concurrency (shuttle):**
   - Two threads sampling simultaneously, a thread freeing while
     another inserts, epoch advancement under contention.

---

## 12. Open questions

1. **Per-alloc allocator latency.** Wrapping `self.0.alloc` with a
   `clock_monotonic_ns` pair gives allocator latency for
   fragmentation investigations. Cost: +50 ns per sampled alloc. Easy
   to add as a field later with a lower sample rate (e.g. 4 MiB).

2. **MUSL / static builds.** The `safe_load` trampoline + SIGSEGV chain
   needs verification on musl. If unreliable, conditionally compile out
   the frame-pointer unwinder on musl targets and fall back to
   no-stack-capture mode.

3. **Multi-runtime selection.** With a single captured handle, all
   allocations land in one trace. If a service runs multiple dial9
   runtimes and wants per-runtime attribution, we'd need a different
   strategy. Punt until the use case is real.

4. **Dynamic ring-buffer sizing.** Today `ring_capacity` is fixed at
   install time. If sustained bursts exhaust the ring, the user bumps
   `ring_capacity` after seeing dropped-samples > 0. Auto-resize or
   per-thread overflow buffers are possible but not needed at default
   sample rates.

---

## 13. Known limitations

1. **`MAX_FRAME_SIZE` bias.** The unwinder stops walking if
   `saved_fp - fp > 256 KiB` (rejects wild pointers). For allocation
   profiling this bias is systematic — allocations inside functions
   with unusually large stack frames (large `Box::pin(future)` state
   machines, large `[u8; N]` locals) will consistently have truncated
   stacks. Plan: raise to 1 MiB with empirical validation of
   false-frame rate. Longer term, a variable-size ring buffer would
   allow capturing full stacks without a fixed frame cap.

2. **SIGSEGV handler ordering.** Applications that install their own
   SIGSEGV handler after dial9 initialization may break the unwinder's
   fault tolerance.

3. **Dealloc contention at extreme rates.** The free queue MPMC
   saturates at ~2.7 M pushes/sec aggregate. Services with 10M+
   deallocs/sec need a producer-side optimization (per-thread batch
   or bloom filter). Liveset is off by default for this reason.
