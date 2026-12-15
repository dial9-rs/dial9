//! This example discusses things to consider when using and setting up dial9 in production
//!
//! It also provides an opinionated set of knobs and environment variables to configure your application.
//!
//! Many applications can run with dial9 enabled all the time. Some applications will have worse performance, especially applications that perform
//! a very small amount of "useful work" per poll. Applications that use an extremely large number of worker threads will experience higher memory usage.
//! For an average production service, Dial9 produces 50-100GB / day.
//!
//! Since dial9 is recording an event on each poll (~50ns), if your polls are very short then this fix cost of overhead will impact your application performance.
//!
//! ### Enabling and disabling
//!
//! - Attaching a runtime to a disabled recorder ([`recorder_disabled`](dial9::recorder_disabled)) in the config
//!   function produces a pass-through: a plain, unmodified tokio runtime with zero dial9 overhead.
//!   [`Dial9TokioHandle::current()`](dial9::Dial9TokioHandle::current) returns an inert
//!   handle, and `handle.spawn` falls through to `tokio::spawn`, so application code does not need branches.
//! - Alternatively, you can install dial9 but leave recording disabled at runtime via the handle's
//!   [`disable()`](dial9::Dial9Handle::disable). This lets a background task flip
//!   recording on and off from dynamic configuration later. It is a larger surface area of code, so it is higher risk.
//!   While disabled:
//!   - Tokio event writes are no-ops behind a relaxed atomic read; the runtime hooks stay installed.
//!   - CPU and scheduler profiling stop sampling: perf events are disabled and ctimer timers are
//!     disarmed, so the kernel takes no samples. This is applied by the flush thread within one
//!     flush cycle (usually a few milliseconds) of `disable()`, and resumed the same way on
//!     `enable()`.
//!   - Memory profiling stops sampling: allocations check one atomic and go straight to the inner
//!     allocator. Frees and reallocs of allocations sampled before the pause are still tracked when
//!     liveset tracking is on.
//!   - Nothing new is recorded once the pause takes effect. Data already buffered then is kept and
//!     written after `enable()`, or at shutdown if recording is still disabled, with its original
//!     timestamps: CPU and scheduler samples taken in the flush cycle before the pause took effect,
//!     and the frees tracked above. Scheduler samples buffered for a thread that stops first are
//!     lost when it stops, as they are while recording.
//!   - `disable()` is therefore not a hard cut-off. Samples the profilers take after it returns,
//!     until the flush thread applies the pause (up to one flush cycle: a 5 ms wait plus that
//!     cycle's write work), are part of that retained data and reach the trace. Do not rely on
//!     `disable()` to keep data generated right after the call out of the trace, for example for
//!     privacy or compliance.
//!
//!   What remains is a small fixed cost: the per-poll hook dispatch, one atomic check per
//!   allocation, the perf ring buffers staying mapped (512 KB each by default: one per CPU for
//!   CPU profiling, one per tracked thread for scheduler events; see `ring_buffer_size`), and
//!   the flush thread waking every 5 ms. Building with
//!   [`recorder_disabled`](dial9::recorder_disabled) avoids all of it, but recording can then
//!   only be turned on by restarting the process.
//!
//! > Note! dial9 must be created _before_ your async runtime. dial9 relies on installing itself into the runtime
//! > telemetry hooks to produce Tokio events.
//!
//! ### The overhead of running dial9
//!
//! 1. Dial9 allocates a 1MB buffer for each thread that records events. If you are recording events from a huge number of threads, this can bloat memory.
//! 2. When Tokio telemetry is enabled, 2 dial9 events will be emitted by every poll. If your poll times are extremely short and your application is CPU bound then this overhead can be significant.
//!
//! Dial9 has many possible components you can enable. The more components, the more data you will produce and the more overhead your application will have.
//!
//! #### CPU Profiling
//! Dial9 has two types of CPU profiling available:
//! 1. CPU profiling (this is what you would normally consider CPU profiling): Dial9 is sampling stack traces that are running on the CPU.
//! 2. Schedule Profiling: dial9 subscribes to the sched-switch linux kernel event and can capture a stack trace when your application is descheduled by the kernel. In order
//!    to subscribe to these events, dial9 must open one perf fd per worker thread.
//!
//! #### Tokio Telemetry
//! The basic Tokio telemetry will install a few hooks:
//! 1. `on_before_poll` and `on_after_poll` callbacks: This have a nanosecond level of overhead on each poll, just from the dynamic dispatch.
//! 2. `on_worker_park/unpark`: When these events happen, dial9 reads a few kernel APIs (~1us) to help to understand how Tokio is interacting with the OS.
//!
//! When you use dial9's spawn method, your futures are wrapped in a future that tracks `wake` events. This is done by instrumenting the waker. This is optional but
//! allows you to understand scheduling delay of the tasks you are running.
//!
//! #### Tracing
//! Dial9 can capture tracing spans through
//! `dial9_utils::tracing_layer::Dial9TracingLayer`. On the scale of tracing,
//! this is fairly low overhead, but deeply nested spans can produce a huge
//! amount of data. We recommend using a very fine-grained filter.
//!
//! ### Metrics
//!
//! Dial9 emits operational metrics about its own internals via a pluggable
//! [`metrique::writer::BoxEntrySink`]. These tell you how the trace pipeline
//! is performing (not application metrics). Wire up a sink with
//! [`RecorderBuilder::metrics_sink`](dial9::RecorderBuilder::metrics_sink) on the
//! recorder, before you build it. If no sink is provided, metrics are discarded.
//!
//! #### Metrics emitted
//!
//! Dial9 emits three metric entries:
//!
//! - **Flush**: each flush cycle (~30 s) and on shutdown.
//!   `EventCount`, `DroppedBatches`, `CpuFlushDuration` (µs),
//!   `FlushDuration` (µs), `LastFlush`.
//!
//! - **TlDrain**: each thread-local buffer drain (~30 s).
//!   `BuffersFlushed`, `BuffersLocked`, `BuffersSkippedBusy`,
//!   `EventsFlushed`, `DeadPruned`, `Duration` (µs).
//!
//! - **ProcessSegment**: per sealed segment processed by the background worker.
//!   `TotalTime` (ms), `Success`/`Failure`, `SegmentIndex`,
//!   `UncompressedSize`/`CompressedSize` (bytes), plus per-stage keys
//!   like `Gzip.Time`, `S3Upload.Success`.
//!
//! #### Example: emit metrics to stderr
//!
//! ```rust,no_run
//! use metrique::local::{LocalFormat, OutputStyle};
//! use metrique::writer::format::FormatExt;
//! use metrique::writer::sink::FlushImmediatelyBuilder;
//!
//! let metrics_sink = FlushImmediatelyBuilder::new().build_boxed(
//!     LocalFormat::new(OutputStyle::Pretty)
//!         .output_to_makewriter(|| std::io::stderr().lock()),
//! );
//! ```
//!
//! Then set it on the recorder when you build it:
//!
//! ```rust,ignore
//! dial9::recorder(writer)
//!     .metrics_sink(metrics_sink)
//!     .build()
//! ```
//!
//! In a test or local-dev scenario you can use the test utilities from
//! `metrique::writer::test_util` to capture and inspect entries programmatically.
//!
//! The rest of this example shows an opinionated way to wire dial9
//! so it can be enabled and tuned with CLI flags or environment variables
//! (via [`clap`]). The same binary can then run in dev, staging, and prod
//! with different tracing behavior, and tooling (CDK, Docker, k8s, etc.)
//! can flip knobs without a rebuild.
//!
//! ### Segment metadata
//!
//! Static build and deployment context belongs in segment metadata so it is
//! available when any rotated segment is loaded independently. This example
//! records the compiled application's Cargo package version in every segment.
//!
//! ### Getting Useful Data
//!
//! To get the most use out of dial9, you need application-specific events in your traces to make sense of your data. The best way to do this is to emit some sort
//! of request id into your dial9 traces. There are a couple of ways to do this:
//!
//! 1. Use `dial9_utils::tracing_layer::Dial9TracingLayer`, which allows dial9
//!    to capture tracing spans directly. Typically, you will select a narrow
//!    set of top-level spans to track.
//! 2. Emit an event when your request starts and when your request stops. Because these should _normally_ always be on the same Tokio Task, we can
//!    correlate post-hoc to figure exactly which polls belonged to which requests.
//!
//! # Configuration (CLI flags / environment variables)
//!
//! Every option can be set as a `--flag` or via its environment variable.
//! Run with `--help` for full usage.
//!
//! | Name                              | Default                         | Meaning                                                       |
//! | --------------------------------- | ------------------------------- | ------------------------------------------------------------- |
//! | `DIAL9_ENABLED`                   | `false`                         | Master switch. `true`/`false` only (Rust `bool::from_str`).   |
//! | `DIAL9_TRACE_DIR`                 | `/tmp/dial9-traces`             | Directory to write rotated trace segments into.               |
//! | `DIAL9_ROTATION_SECS`             | `60`                            | Rotation period in seconds, measured monotonically from writer start. |
//! | `DIAL9_MAX_DISK_USAGE_MB`         | `1024`                          | Upper bound on total on-disk bytes (old files evicted).       |
//! | `DIAL9_S3_BUCKET`                 | unset / empty                   | When set, sealed segments are gzip-uploaded to this bucket.   |
//! | `DIAL9_SERVICE_NAME`              | binary name                     | Service name used in the S3 key layout (required with S3).    |
//! | `DIAL9_CPU_PROFILE_ENABLED`       | `true` on Linux, `false` else   | Enables `perf_event_open`-based CPU sampling.                 |
//! | `DIAL9_CPU_SAMPLE_HZ`             | `99`                            | Sampling frequency for CPU profiling.                         |
//! | `DIAL9_SCHEDULE_PROFILE_ENABLED`  | `true` on Linux, `false` else   | Enables per-worker scheduler event capture (context switches).|
//!
//! # Invalid configuration
//!
//! Invalid operator input for the knobs above (unknown boolean, non-numeric
//! duration, etc.) is caught by `clap` and exits with a diagnostic, as it
//! would for any misconfigured CLI tool. Invalid _dial9_ configuration
//! (writer I/O failure, unwritable trace directory, etc.) is caught by the
//! config function, which logs the error and returns a disabled recorder
//! ([`recorder_disabled`](dial9::recorder_disabled)), attaching a plain
//! tokio runtime with telemetry disabled. A bad trace config must never take
//! down prod.
//!
//! # Running the example
//!
//! ```sh
//! # plain run: telemetry disabled
//! cargo run --example production_use
//!
//! # basic local tracing (env var)
//! DIAL9_ENABLED=true cargo run --example production_use
//!
//! # basic local tracing (CLI flag)
//! cargo run --example production_use -- --enabled
//!
//! # with CPU profiling + schedule events (Linux, requires feature flag)
//! DIAL9_ENABLED=true \
//!   cargo run --features cpu-profiling --example production_use
//!
//! # with S3 upload (requires feature flag and AWS creds in env)
//! cargo run --features worker-s3 --example production_use -- \
//!   --enabled --s3-bucket my-trace-bucket --service-name my-service
//! ```

use std::io;
use std::time::Duration;

use clap::Parser;
use dial9::{
    AttachedRuntime, Dial9HandleTokioExt, Disk, DiskBuffer, Recorder, RecorderBuilder,
    RecorderPipelineExt, TokioAttachOptions,
};
use metrique::local::{LocalFormat, OutputStyle};
use metrique::writer::format::FormatExt;
use metrique::writer::sink::FlushImmediatelyBuilder;

const LINUX: bool = cfg!(target_os = "linux");

/// Opinionated configuration for a production dial9 deployment.
///
/// All fields can be set via environment variables (shown in help) or CLI flags.
#[derive(Debug, Parser)]
struct Dial9Opts {
    /// Master switch for dial9 telemetry.
    #[arg(long, env = "DIAL9_ENABLED", default_value_t = false)]
    enabled: bool,

    /// Directory to write rotated trace segments into.
    #[arg(long, env = "DIAL9_TRACE_DIR", default_value = "/tmp/dial9-traces")]
    trace_dir: String,

    /// Rotation period in seconds, measured monotonically from writer start.
    #[arg(long, env = "DIAL9_ROTATION_SECS", default_value_t = 60)]
    rotation_secs: u64,

    /// Upper bound on total on-disk usage in MiB (old files evicted).
    #[arg(long, env = "DIAL9_MAX_DISK_USAGE_MB", default_value_t = 1024)]
    max_disk_usage_mb: u64,

    /// S3 bucket for uploading sealed segments (requires --service-name).
    #[arg(long, env = "DIAL9_S3_BUCKET", requires = "service_name")]
    s3_bucket: Option<String>,

    /// Service name used in the S3 key layout.
    #[arg(long, env = "DIAL9_SERVICE_NAME")]
    service_name: Option<String>,

    /// Enable perf_event_open-based CPU sampling (Linux only).
    #[arg(long, env = "DIAL9_CPU_PROFILE_ENABLED", default_value_t = LINUX)]
    cpu_profile_enabled: bool,

    /// Sampling frequency for CPU profiling.
    #[arg(long, env = "DIAL9_CPU_SAMPLE_HZ", default_value_t = 99)]
    cpu_sample_hz: u64,

    /// Enable per-worker scheduler event capture (Linux only).
    #[arg(long, env = "DIAL9_SCHEDULE_PROFILE_ENABLED", default_value_t = LINUX)]
    schedule_profile_enabled: bool,
}

impl Dial9Opts {
    fn rotation(&self) -> Duration {
        Duration::from_secs(self.rotation_secs)
    }

    fn max_disk_usage_bytes(&self) -> u64 {
        self.max_disk_usage_mb.saturating_mul(1024 * 1024)
    }
}

/// Emit dial9 operational metrics (Flush, TlDrain, ProcessSegment) to stderr.
/// In production, you would typically pass the `ServiceMetrics` sink that
/// your application already uses.
fn stderr_metrics_sink() -> metrique::writer::BoxEntrySink {
    FlushImmediatelyBuilder::new().build_boxed(
        LocalFormat::new(OutputStyle::Pretty).output_to_makewriter(|| std::io::stderr().lock()),
    )
}

/// Plug the perf `Source`s selected by the operator onto the recorder builder,
/// before it is built.
#[cfg(feature = "cpu-profiling")]
fn configure_sources(mut core: RecorderBuilder<Disk>, opts: &Dial9Opts) -> RecorderBuilder<Disk> {
    use dial9::RecorderPerfExt;
    use dial9::cpu::{CpuProfilingConfig, SchedEventConfig};
    if opts.cpu_profile_enabled {
        core =
            core.with_cpu_profiling(CpuProfilingConfig::default().frequency_hz(opts.cpu_sample_hz));
    }
    if opts.schedule_profile_enabled {
        core = core.with_sched_events(SchedEventConfig::default());
    }
    core
}

#[cfg(not(feature = "cpu-profiling"))]
fn configure_sources(core: RecorderBuilder<Disk>, _opts: &Dial9Opts) -> RecorderBuilder<Disk> {
    core
}

/// Build the [`Recorder`] [`my_config`] attaches a runtime to.
///
/// `--enabled false` and any writer I/O failure (unwritable `trace_dir`,
/// zero-sized budget, etc.) return a disabled recorder ([`recorder_disabled`]),
/// which attaches a plain tokio runtime. In both
/// cases `Dial9TokioHandle::current()` returns an inert handle and
/// `handle.spawn` delegates to `tokio::spawn`, so application code does not
/// need to branch on whether dial9 is running.
///
/// [`recorder_disabled`]: dial9::recorder_disabled
fn configure_dial9(opts: &Dial9Opts) -> Recorder {
    if !opts.enabled {
        return dial9::recorder_disabled();
    }

    if let Err(e) = std::fs::create_dir_all(&opts.trace_dir) {
        eprintln!("warning: could not create {}: {e}", opts.trace_dir);
    }
    warn_if_feature_missing(opts);

    let base_path = opts.trace_dir.trim_end_matches('/').to_string();
    let max_disk = opts.max_disk_usage_bytes();
    let max_file_size = (max_disk / 4).max(16 * 1024 * 1024);

    let writer = match DiskBuffer::builder()
        .base_path(base_path)
        .max_file_size(max_file_size)
        .max_total_size(max_disk)
        .rotation_period(opts.rotation())
        .build()
    {
        Ok(writer) => writer,
        Err(e) => {
            // A bad trace config must never take down prod: fall back to a
            // plain tokio runtime with telemetry disabled.
            eprintln!("warning: could not open trace writer: {e}; running without telemetry");
            return dial9::recorder_disabled();
        }
    };

    let core = configure_sources(
        dial9::recorder(writer)
            .segment_metadata([(
                "application.version".to_string(),
                env!("CARGO_PKG_VERSION").to_string(),
            )])
            .metrics_sink(stderr_metrics_sink()),
        opts,
    );

    #[cfg(feature = "worker-s3")]
    if let (Some(bucket), Some(service_name)) = (opts.s3_bucket.clone(), opts.service_name.clone())
    {
        use dial9::s3::S3Config;
        let s3 = S3Config::builder()
            .bucket(bucket)
            .service_name(service_name)
            .build();
        return core.with_s3_uploader(s3).build();
    }

    core.build()
}

/// Complain at startup when the operator asked for something a feature flag
/// disables, so silent misconfiguration doesn't go unnoticed.
fn warn_if_feature_missing(opts: &Dial9Opts) {
    if cfg!(not(feature = "cpu-profiling"))
        && (opts.cpu_profile_enabled || opts.schedule_profile_enabled)
    {
        eprintln!(
            "warning: cpu/schedule profiling requested but --features cpu-profiling not enabled; ignoring"
        );
    }
    if cfg!(not(feature = "worker-s3")) && opts.s3_bucket.is_some() {
        eprintln!(
            "warning: DIAL9_S3_BUCKET set but --features worker-s3 not enabled; traces only on local disk"
        );
    }
}

fn my_config() -> io::Result<AttachedRuntime> {
    let opts = Dial9Opts::parse();
    eprintln!(
        "dial9 telemetry: {}",
        if opts.enabled {
            format!("enabled, writing to {}", opts.trace_dir)
        } else {
            "disabled (set DIAL9_ENABLED=true or --enabled to enable)".into()
        }
    );
    let recorder = configure_dial9(&opts);

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();

    let runtime = recorder.handle().attach_tokio_runtime(
        builder,
        TokioAttachOptions::builder()
            .task_tracking_enabled(true)
            .build(),
    )?;
    Ok((recorder, runtime))
}

async fn workload_task(id: usize) {
    for i in 0..5 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        if i == 0 && id.is_multiple_of(25) {
            println!("task {id} working");
        }
    }
}

#[dial9::main(config = my_config)]
async fn main() {
    let tasks: Vec<_> = (0..100).map(|i| dial9::spawn(workload_task(i))).collect();
    for task in tasks {
        let _ = task.await;
    }
    println!("workload finished");
}
