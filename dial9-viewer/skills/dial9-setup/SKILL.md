---
name: dial9-setup
description: Instrument a Tokio application with dial9 so it records runtime traces. Use when the user wants to add dial9 to a project, profile or trace a Tokio or async Rust service, record a dial9 trace, set up `#[dial9::main]`, CPU profiling or the tracing span layer, or asks why no trace file was written. Covers the build flags, the Cargo.toml dependencies and features, a complete main.rs, where trace files land, and how to hand them to the analysis skills.
---

# Instrumenting an application with dial9

dial9 records what the Tokio runtime does (every poll, wake, task spawn and terminate, worker park and unpark, queue depth) into trace files that you analyze afterwards. On Linux it can also record CPU and scheduler stack samples.

| Data | Linux | macOS |
|------|-------|-------|
| Tokio events, wake events, `tracing` spans | yes | yes |
| CPU and scheduler samples (`cpu-profiling`) | yes | no: builds and runs, records no samples |
| Task dumps (`taskdump`) | yes | no: compile error |

## 1. Build flags

dial9 instruments Tokio through runtime hooks that exist only under `--cfg tokio_unstable`, and CPU and memory profiling on x86-64 need frame pointers. Create `.cargo/config.toml` at the project (or workspace) root; these flags do not go in `Cargo.toml`:

```toml
[build]
rustflags = ["--cfg", "tokio_unstable"]

[target.'cfg(target_arch = "x86_64")']
rustflags = ["--cfg", "tokio_unstable", "-C", "force-frame-pointers=yes"]
```

Cargo uses the target list instead of `[build]` on x86-64, so it repeats `--cfg tokio_unstable`. A `RUSTFLAGS` environment variable replaces both lists: if one is set, put the flags there instead. Without `tokio_unstable` everything still builds, but only tasks spawned through `dial9::spawn` get poll events, and spawn/terminate events and queue depth are missing.

## 2. Dependencies

```toml
[dependencies]
dial9 = { version = "0.5", features = ["tokio"] }
tokio = { version = "1", features = ["full"] }
```

`dial9` has no default features; `tokio` is required for `#[dial9::main]` and the runtime integration. Optional features:

| Feature | Adds |
|---------|------|
| `cpu-profiling` | CPU stack samples and scheduler events (Linux) |
| `schedule-latency` | Tokio's own per-poll scheduling latency (Tokio 1.54 or newer) |
| `memory-profiling` | sampled heap allocations and leak detection (also needs `Dial9Allocator` as `#[global_allocator]`) |
| `worker-s3` | uploads sealed trace segments to S3 |
| `taskdump` | async backtraces when a task goes idle (Linux only) |

## 3. main.rs

`#[dial9::main]` replaces `#[tokio::main]`. Its `config` function builds the recorder and the runtime attached to it:

```rust
use std::io;
use std::time::Duration;

use dial9::{AttachedRuntime, Dial9HandleTokioExt, DiskBuffer, TokioAttachOptions};

fn dial9_config() -> io::Result<AttachedRuntime> {
    let writer = DiskBuffer::builder()
        .base_path("traces")
        .max_total_size(256 * 1024 * 1024)
        .build()?;
    let recorder = dial9::recorder(writer).build();

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    let runtime = recorder.handle().attach_tokio_runtime(
        builder,
        TokioAttachOptions::builder().task_tracking_enabled(true).build(),
    )?;
    Ok((recorder, runtime))
}

#[dial9::main(config = dial9_config)]
async fn main() {
    let tasks: Vec<_> = (0..10)
        .map(|i| dial9::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10 * i)).await;
        }))
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
}
```

- `dial9::spawn` is `tokio::spawn` plus wake tracking: the trace then shows when a task was woken, not only when it ran. `tokio::spawn` tasks are still recorded, without wakes. For a `JoinSet`, use `set.spawn_traced(..)` from `dial9::JoinSetExt`.
- `dial9::recorder(writer)` with `?` stops startup when the trace directory cannot be created. In production, `dial9::recorder_or_disabled(writer)` (no `?`) runs the app without telemetry instead and logs the error through `tracing`.
- When `main` returns, the macro shuts the runtime down and flushes the last trace segment, with a 1 s deadline (`#[dial9::main(config = dial9_config, graceful_shutdown = Duration::from_secs(5))]` to change it).

For a service, `#[dial9::main(config = dial9::recorder_from_env)]` reads the configuration from the environment instead. It records only with `DIAL9_ENABLED=true`, into `$DIAL9_TRACE_DIR/<boot_id>/` (`DIAL9_TRACE_DIR` defaults to `/tmp/dial9-traces`), and turns on CPU profiling by itself on Linux when the `cpu-profiling` feature is on.

### Without the macro

```rust
use std::time::Duration;

use dial9::{Dial9HandleTokioExt, DiskBuffer, TokioAttachOptions};

fn main() -> std::io::Result<()> {
    let writer = DiskBuffer::builder()
        .base_path("traces")
        .max_total_size(256 * 1024 * 1024)
        .build()?;
    let recorder = dial9::recorder(writer).build();

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    let runtime = recorder
        .handle()
        .attach_tokio_runtime(builder, TokioAttachOptions::default())?;

    dial9::block_on(&runtime, async {
        // the application
    });

    drop(runtime);
    recorder.graceful_shutdown(Duration::from_secs(1));
    Ok(())
}
```

Use `dial9::block_on`, not `runtime.block_on`: the latter polls the root future outside any task, so none of its polls reach the trace. Drop the runtime before `graceful_shutdown`, so its workers flush first.

## 4. CPU profiling (Linux)

Add the `cpu-profiling` feature and register the profilers on the recorder:

```rust
use dial9::RecorderPerfExt;
use dial9::cpu::{CpuProfilingConfig, SchedEventConfig};

let recorder = dial9::recorder(writer)
    .with_cpu_profiling(CpuProfilingConfig::default())
    .with_sched_events(SchedEventConfig::default())
    .build();
```

CPU samples need `kernel.perf_event_paranoid` at 2 or lower, scheduler events at 1 or lower (`cat /proc/sys/kernel/perf_event_paranoid`, `sudo sysctl kernel.perf_event_paranoid=1`). Without perf access, CPU profiling falls back to a timer-based sampler. On 64-bit Arm Linux, use `CpuProfilingConfig::default().recover_leaf_callers(true)` and `SchedEventConfig::default().recover_leaf_callers(true)` instead of the frame-pointer flag.

## 5. `tracing` spans

`Dial9TracingLayer` from the `dial9-utils` crate records span enter and exit, so the trace shows what ran inside each poll. Keep `dial9-utils` on the same version as `dial9`:

```toml
dial9-utils = { version = "0.5", features = ["tracing-layer"] }
tracing = "0.1"
tracing-subscriber = "0.3"
```

Install it at the start of `main` (inside the `#[dial9::main]` body works):

```rust
use dial9_utils::tracing_layer::Dial9TracingLayer;
use tracing_subscriber::prelude::*;

tracing_subscriber::registry()
    .with(tracing_subscriber::fmt::layer())
    .with(
        Dial9TracingLayer::new().with_filter(
            tracing_subscriber::filter::Targets::new()
                .with_target("my_app", tracing::Level::TRACE)
                .with_default(tracing::Level::ERROR),
        ),
    )
    .init();
```

`my_app` is the crate the spans are in: the package name with `-` written as `_`, or `<name>` for a `src/bin/<name>.rs` binary. Then any `#[tracing::instrument]` function or `tracing::info_span!` in it lands in the trace. Filter carefully: each span enter and exit costs roughly 650 to 800 ns, and libraries like the AWS SDK emit over 100K spans per second.

## 6. Where the trace goes, and analyzing it

- `DiskBuffer` writes into `base_path` (relative paths resolve against the working directory): `trace.0.bin`, `trace.1.bin`, and so on. A segment is sealed every 60 s (`rotation_period`), when it reaches `max_file_size`, and at shutdown; the one being written is `trace.N.bin.active`. Past `max_total_size` the oldest segments are deleted.
- `recorder_from_env` writes into `$DIAL9_TRACE_DIR/<boot_id>/`, a new directory per process run. Give the tools that directory, not `$DIAL9_TRACE_DIR`: they read the trace files in the directory they are given and do not descend into subdirectories.

Analyze it with the `dial9-toolkit` skill: run its `analyze.js` (in that skill's `scripts` directory) with `node`, on one file or on the directory, for example `traces/`. The report opens with setup diagnostics (missing frame pointers, missing wake events, recorded without `tokio_unstable`), so run it on the first trace to confirm the setup works. To browse the trace in the viewer instead: `cargo install --locked dial9 --features cli`, then `dial9 serve --local-dir traces` and open `http://localhost:3000`.
