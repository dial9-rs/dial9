//! Environment-driven configuration for the `#[dial9::main]` macro.
//!
//! [`recorder_from_env`] reads the standard `DIAL9_*` variables and returns the
//! recorder plus its instrumented Tokio runtime, ready to hand to
//! `#[dial9::main]`. With `DIAL9_ENABLED` off it returns a writer-free disabled
//! recorder and a plain Tokio runtime; a writer-setup failure is logged at
//! `error!` and downgraded the same way. Only a failure to build the Tokio
//! runtime itself surfaces as `Err`.
//!
//! [`recorder_from_env_builder`] is the same flow with code-supplied inputs: the
//! trace writer, where the variables are read from, and the Tokio runtime setup.

use std::env::VarError;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dial9_core::buffer::{BufferMode, Disk, DiskBuffer, SegmentWriter};
use dial9_core::recording::Recorder;
use dial9_tokio_telemetry::telemetry::{
    AttachedRuntime, Dial9HandleTokioExt, TaskDumpConfig, TokioAttachOptions,
};

#[cfg(feature = "worker-s3")]
use dial9_tokio_telemetry::telemetry::{RecorderPipelineExt, RecorderS3ClientExt};

#[cfg(any(
    feature = "cpu-profiling",
    feature = "process-resource",
    feature = "linux-socket",
    feature = "memory-profiling"
))]
use dial9_tokio_telemetry::telemetry::RecorderPerfExt;

const ENV_DIAL9_ENABLED: &str = "DIAL9_ENABLED";
const ENV_DIAL9_TRACE_DIR: &str = "DIAL9_TRACE_DIR";
const ENV_DIAL9_ROTATION_SECS: &str = "DIAL9_ROTATION_SECS";
const ENV_DIAL9_MAX_DISK_USAGE_MB: &str = "DIAL9_MAX_DISK_USAGE_MB";
const ENV_DIAL9_MAX_FILE_SIZE_MB: &str = "DIAL9_MAX_FILE_SIZE_MB";
const ENV_DIAL9_TOKIO_INSTRUMENTATION_ENABLED: &str = "DIAL9_TOKIO_INSTRUMENTATION_ENABLED";
const ENV_DIAL9_TASK_TRACKING_ENABLED: &str = "DIAL9_TASK_TRACKING_ENABLED";
const ENV_DIAL9_RUNTIME_NAME: &str = "DIAL9_RUNTIME_NAME";
const ENV_DIAL9_S3_BUCKET: &str = "DIAL9_S3_BUCKET";
const ENV_DIAL9_SERVICE_NAME: &str = "DIAL9_SERVICE_NAME";
const ENV_DIAL9_S3_PREFIX: &str = "DIAL9_S3_PREFIX";
const ENV_DIAL9_CPU_PROFILE_ENABLED: &str = "DIAL9_CPU_PROFILE_ENABLED";
const ENV_DIAL9_CPU_SAMPLE_HZ: &str = "DIAL9_CPU_SAMPLE_HZ";
const ENV_DIAL9_RECOVER_LEAF_CALLERS: &str = "DIAL9_RECOVER_LEAF_CALLERS";
const ENV_DIAL9_SCHEDULE_PROFILE_ENABLED: &str = "DIAL9_SCHEDULE_PROFILE_ENABLED";
const ENV_DIAL9_MEMORY_PROFILE_ENABLED: &str = "DIAL9_MEMORY_PROFILE_ENABLED";
const ENV_DIAL9_MEMORY_SAMPLE_RATE_BYTES: &str = "DIAL9_MEMORY_SAMPLE_RATE_BYTES";
const ENV_DIAL9_MEMORY_TRACK_LIVESET: &str = "DIAL9_MEMORY_TRACK_LIVESET";
const ENV_DIAL9_TASK_DUMP_ENABLED: &str = "DIAL9_TASK_DUMP_ENABLED";
const ENV_DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS: &str = "DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS";
const ENV_DIAL9_PROCESS_RESOURCE_USAGE_ENABLED: &str = "DIAL9_PROCESS_RESOURCE_USAGE_ENABLED";
const ENV_DIAL9_PROCESS_RESOURCE_USAGE_SAMPLE_INTERVAL_MS: &str =
    "DIAL9_PROCESS_RESOURCE_USAGE_SAMPLE_INTERVAL_MS";
const ENV_DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED: &str = "DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED";
const ENV_DIAL9_SOCKET_ACCEPT_QUEUES_SAMPLE_INTERVAL_MS: &str =
    "DIAL9_SOCKET_ACCEPT_QUEUES_SAMPLE_INTERVAL_MS";
const ENV_DIAL9_GC_DEAD_NAMESPACES: &str = "DIAL9_GC_DEAD_NAMESPACES";

const DEFAULT_ENABLED: bool = false;
const DEFAULT_TRACE_DIR: &str = "/tmp/dial9-traces";
const DEFAULT_S3_PREFIX: &str = "dial9-traces";
const DEFAULT_MAX_DISK_USAGE_MB: u64 = 1024;
const DEFAULT_TASK_TRACKING_ENABLED: bool = true;
const DEFAULT_GC_DEAD_NAMESPACES: bool = true;
const DEFAULT_CPU_PROFILE_ENABLED: bool = cfg!(all(target_os = "linux", feature = "cpu-profiling"));
const DEFAULT_SCHEDULE_PROFILE_ENABLED: bool =
    cfg!(all(target_os = "linux", feature = "cpu-profiling"));
const DEFAULT_MEMORY_PROFILE_ENABLED: bool = false;
const DEFAULT_RECOVER_LEAF_CALLERS: bool = false;
const DEFAULT_TASK_DUMP_ENABLED: bool = false;
const DEFAULT_PROCESS_RESOURCE_USAGE_ENABLED: bool = cfg!(all(unix, feature = "process-resource"));

const BYTES_PER_MIB: u64 = 1024 * 1024;

trait EnvSource {
    fn get(&self, name: &str) -> Result<String, std::env::VarError>;
}

struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn get(&self, name: &str) -> Result<String, std::env::VarError> {
        std::env::var(name)
    }
}

impl<S: EnvSource + ?Sized> EnvSource for &S {
    fn get(&self, name: &str) -> Result<String, std::env::VarError> {
        (*self).get(name)
    }
}

type Lookup = dyn Fn(&str) -> Result<String, VarError>;

/// A caller-supplied variable lookup (see [`RecorderFromEnvBuilder::env`]).
struct LookupEnv(Box<Lookup>);

impl EnvSource for LookupEnv {
    fn get(&self, name: &str) -> Result<String, VarError> {
        (self.0)(name)
    }
}

/// Builds the enabled recorder, or `None` when the writer cannot be created.
type BuildEnvRecorder = dyn FnOnce(EnvRecorderSettings<'_>) -> Option<Recorder>;

/// A caller-supplied trace writer, with its buffer mode erased.
struct EnvWriter(Box<BuildEnvRecorder>);

type ConfigureRuntime = Box<dyn FnOnce(&mut tokio::runtime::Builder)>;

/// A future that builds the S3 client on the pipeline worker (see
/// [`RecorderFromEnvBuilder::try_s3_async`]).
#[cfg(feature = "worker-s3")]
type BoxedS3ClientFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<aws_sdk_s3::Client, dial9_destinations_s3::FailureBehavior>,
            > + Send,
    >,
>;

/// The S3 client supplied in code: built already, or built on the pipeline
/// worker. Held until `build` resolves the `S3Config` from `DIAL9_S3_*`.
/// Mirrors the private `S3ClientSource` in `dial9-destinations-s3`, which is
/// not public, so it can't be reused here.
#[cfg(feature = "worker-s3")]
enum S3ClientSource {
    Ready(aws_sdk_s3::Client),
    Future(BoxedS3ClientFuture),
}

/// Recorder inputs supplied in code through [`RecorderFromEnvBuilder`].
#[derive(Default)]
struct CodeInputs {
    writer: Option<EnvWriter>,
    segment_metadata: Vec<(String, String)>,
    #[cfg(feature = "worker-s3")]
    s3_client: Option<S3ClientSource>,
}

#[derive(Debug)]
struct ParsedEnvConfig {
    enabled: Option<bool>,
    trace_dir: Option<PathBuf>,
    rotation_period: Option<Duration>,
    max_total_size: Option<u64>,
    max_file_size: Option<u64>,
    tokio_instrumentation_enabled: Option<bool>,
    task_tracking_enabled: Option<bool>,
    runtime_name: Option<String>,
    s3: Option<ParsedS3Config>,
    cpu_profile_enabled: Option<bool>,
    cpu_sample_hz: Option<u64>,
    recover_leaf_callers: Option<bool>,
    schedule_profile_enabled: Option<bool>,
    memory_profile_enabled: Option<bool>,
    memory_sample_rate_bytes: Option<u64>,
    memory_track_liveset: Option<bool>,
    task_dump_enabled: Option<bool>,
    task_dump_idle_threshold: Option<Duration>,
    process_resource_usage_enabled: Option<bool>,
    process_resource_usage_sample_interval: Option<Duration>,
    socket_accept_queues_enabled: Option<bool>,
    socket_accept_queues_sample_interval: Option<Duration>,
    gc_dead_namespaces: Option<bool>,
}

#[derive(Debug)]
#[cfg_attr(not(feature = "worker-s3"), allow(dead_code))]
struct ParsedS3Config {
    bucket: String,
    service_name: Option<String>,
    prefix: Option<String>,
}

#[derive(Debug)]
#[cfg_attr(not(feature = "worker-s3"), allow(dead_code))]
struct ResolvedS3Config {
    bucket: String,
    service_name: Option<String>,
    prefix: String,
}

#[derive(Debug)]
#[cfg_attr(not(feature = "memory-profiling"), allow(dead_code))]
struct ResolvedMemoryProfilingConfig {
    // None means MemoryProfilingConfig::default() owns the sample rate.
    sample_rate_bytes: Option<u64>,
    // None means MemoryProfilingConfig::default() owns the liveset setting.
    track_liveset: Option<bool>,
}

#[derive(Debug)]
struct ResolvedEnvConfig {
    enabled: bool,
    trace_dir: PathBuf,

    // None means the underlying DiskBuffer builder owns the default.
    rotation_period: Option<Duration>,

    max_total_size: u64,

    // None means the underlying DiskBuffer builder owns the default.
    max_file_size: Option<u64>,

    tokio_instrumentation_enabled: Option<bool>,

    task_tracking_enabled: bool,

    // Optional config: None means do not set a runtime name.
    runtime_name: Option<String>,

    // Optional integration: None means do not configure S3 upload.
    s3: Option<ResolvedS3Config>,

    cpu_profile_enabled: bool,

    // None means CpuProfilingConfig::default() owns the sample rate.
    cpu_sample_hz: Option<u64>,

    recover_leaf_callers: bool,

    schedule_profile_enabled: bool,

    // Optional source: Some(_) installs memory profiling; None leaves it disabled.
    memory_profiling: Option<ResolvedMemoryProfilingConfig>,

    task_dump_enabled: bool,

    // None means TaskDumpConfig::default() owns the idle threshold.
    task_dump_idle_threshold: Option<Duration>,

    process_resource_usage_enabled: bool,

    // None means ProcessResourceUsageConfig::default() owns the sample interval.
    process_resource_usage_sample_interval: Option<Duration>,

    // Optional source: Some(true) registers it; otherwise leave the builder untouched.
    socket_accept_queues_enabled: Option<bool>,

    // None means SocketAcceptQueuesConfig::default() owns the sample interval.
    socket_accept_queues_sample_interval: Option<Duration>,

    gc_dead_namespaces: bool,
}

struct RuntimeEnvConfig {
    tokio_instrumentation_enabled: Option<bool>,
    task_tracking_enabled: bool,
    runtime_name: Option<String>,
    cpu_profile_enabled: bool,
    #[cfg_attr(not(feature = "cpu-profiling"), allow(dead_code))]
    cpu_sample_hz: Option<u64>,
    #[cfg_attr(not(feature = "cpu-profiling"), allow(dead_code))]
    recover_leaf_callers: bool,
    schedule_profile_enabled: bool,
    task_dump_enabled: bool,
    task_dump_idle_threshold: Option<Duration>,
    process_resource_usage_enabled: bool,
    #[cfg_attr(not(feature = "process-resource"), allow(dead_code))]
    process_resource_usage_sample_interval: Option<Duration>,
    socket_accept_queues_enabled: Option<bool>,
    #[cfg_attr(not(feature = "linux-socket"), allow(dead_code))]
    socket_accept_queues_sample_interval: Option<Duration>,
}

/// Everything besides the writer that goes into the enabled recorder.
struct EnvRecorderSettings<'a> {
    runtime: &'a RuntimeEnvConfig,
    segment_metadata: Vec<(String, String)>,
    s3: Option<ResolvedS3Config>,
    #[cfg(feature = "worker-s3")]
    s3_client: Option<S3ClientSource>,
    #[cfg(feature = "memory-profiling")]
    memory_profiling: Option<dial9_perf_self_profile::memory_profiling::MemoryProfilingConfig>,
}

/// Variables that only configure the default disk writer, with whether each was set.
fn disk_writer_vars(parsed: &ParsedEnvConfig) -> [(&'static str, bool); 5] {
    [
        (ENV_DIAL9_TRACE_DIR, parsed.trace_dir.is_some()),
        (ENV_DIAL9_ROTATION_SECS, parsed.rotation_period.is_some()),
        (ENV_DIAL9_MAX_DISK_USAGE_MB, parsed.max_total_size.is_some()),
        (ENV_DIAL9_MAX_FILE_SIZE_MB, parsed.max_file_size.is_some()),
        (
            ENV_DIAL9_GC_DEAD_NAMESPACES,
            parsed.gc_dead_namespaces.is_some(),
        ),
    ]
}

fn parse_env_config(env: &impl EnvSource) -> ParsedEnvConfig {
    let env = EnvSourceParser::new(env);

    let max_total_size = env
        .get_positive_u64(ENV_DIAL9_MAX_DISK_USAGE_MB)
        .map(|mb| mb.saturating_mul(BYTES_PER_MIB));
    let max_file_size = env
        .get_positive_u64(ENV_DIAL9_MAX_FILE_SIZE_MB)
        .map(|mb| mb.saturating_mul(BYTES_PER_MIB));
    let s3 = env
        .get_string(ENV_DIAL9_S3_BUCKET)
        .map(|bucket| ParsedS3Config {
            bucket,
            service_name: env.get_string(ENV_DIAL9_SERVICE_NAME),
            prefix: env.get_string(ENV_DIAL9_S3_PREFIX),
        });

    ParsedEnvConfig {
        enabled: env.get_bool(ENV_DIAL9_ENABLED),
        trace_dir: env.get_string(ENV_DIAL9_TRACE_DIR).map(PathBuf::from),
        rotation_period: env
            .get_positive_u64(ENV_DIAL9_ROTATION_SECS)
            .map(Duration::from_secs),
        max_total_size,
        max_file_size,
        tokio_instrumentation_enabled: env.get_bool(ENV_DIAL9_TOKIO_INSTRUMENTATION_ENABLED),
        task_tracking_enabled: env.get_bool(ENV_DIAL9_TASK_TRACKING_ENABLED),
        runtime_name: env.get_string(ENV_DIAL9_RUNTIME_NAME),
        s3,
        cpu_profile_enabled: env.get_bool(ENV_DIAL9_CPU_PROFILE_ENABLED),
        cpu_sample_hz: env.get_positive_u64(ENV_DIAL9_CPU_SAMPLE_HZ),
        recover_leaf_callers: env.get_bool(ENV_DIAL9_RECOVER_LEAF_CALLERS),
        schedule_profile_enabled: env.get_bool(ENV_DIAL9_SCHEDULE_PROFILE_ENABLED),
        memory_profile_enabled: env.get_bool(ENV_DIAL9_MEMORY_PROFILE_ENABLED),
        memory_sample_rate_bytes: env.get_positive_u64(ENV_DIAL9_MEMORY_SAMPLE_RATE_BYTES),
        memory_track_liveset: env.get_bool(ENV_DIAL9_MEMORY_TRACK_LIVESET),
        task_dump_enabled: env.get_bool(ENV_DIAL9_TASK_DUMP_ENABLED),
        task_dump_idle_threshold: env
            .get_positive_u64(ENV_DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS)
            .map(Duration::from_millis),
        process_resource_usage_enabled: env.get_bool(ENV_DIAL9_PROCESS_RESOURCE_USAGE_ENABLED),
        process_resource_usage_sample_interval: env
            .get_positive_u64(ENV_DIAL9_PROCESS_RESOURCE_USAGE_SAMPLE_INTERVAL_MS)
            .map(Duration::from_millis),
        socket_accept_queues_enabled: env.get_bool(ENV_DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED),
        socket_accept_queues_sample_interval: env
            .get_positive_u64(ENV_DIAL9_SOCKET_ACCEPT_QUEUES_SAMPLE_INTERVAL_MS)
            .map(Duration::from_millis),
        gc_dead_namespaces: env.get_bool(ENV_DIAL9_GC_DEAD_NAMESPACES),
    }
}

fn resolve_env_config(parsed: ParsedEnvConfig) -> ResolvedEnvConfig {
    let max_total_size = parsed
        .max_total_size
        .unwrap_or_else(|| DEFAULT_MAX_DISK_USAGE_MB.saturating_mul(BYTES_PER_MIB));
    let memory_profiling = parsed
        .memory_profile_enabled
        .unwrap_or(DEFAULT_MEMORY_PROFILE_ENABLED)
        .then_some(ResolvedMemoryProfilingConfig {
            sample_rate_bytes: parsed.memory_sample_rate_bytes,
            track_liveset: parsed.memory_track_liveset,
        });

    ResolvedEnvConfig {
        enabled: parsed.enabled.unwrap_or(DEFAULT_ENABLED),
        trace_dir: parsed
            .trace_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TRACE_DIR)),
        rotation_period: parsed.rotation_period,
        max_total_size,
        max_file_size: parsed.max_file_size,
        tokio_instrumentation_enabled: parsed.tokio_instrumentation_enabled,
        task_tracking_enabled: parsed
            .task_tracking_enabled
            .unwrap_or(DEFAULT_TASK_TRACKING_ENABLED),
        runtime_name: parsed.runtime_name,
        s3: parsed.s3.map(|s3| ResolvedS3Config {
            bucket: s3.bucket,
            service_name: s3.service_name,
            prefix: s3.prefix.unwrap_or_else(|| DEFAULT_S3_PREFIX.to_string()),
        }),
        cpu_profile_enabled: parsed
            .cpu_profile_enabled
            .unwrap_or(DEFAULT_CPU_PROFILE_ENABLED),
        cpu_sample_hz: parsed.cpu_sample_hz,
        recover_leaf_callers: parsed
            .recover_leaf_callers
            .unwrap_or(DEFAULT_RECOVER_LEAF_CALLERS),
        schedule_profile_enabled: parsed
            .schedule_profile_enabled
            .unwrap_or(DEFAULT_SCHEDULE_PROFILE_ENABLED),
        memory_profiling,
        task_dump_enabled: parsed
            .task_dump_enabled
            .unwrap_or(DEFAULT_TASK_DUMP_ENABLED),
        task_dump_idle_threshold: parsed.task_dump_idle_threshold,
        process_resource_usage_enabled: parsed
            .process_resource_usage_enabled
            .unwrap_or(DEFAULT_PROCESS_RESOURCE_USAGE_ENABLED),
        process_resource_usage_sample_interval: parsed.process_resource_usage_sample_interval,
        socket_accept_queues_enabled: parsed.socket_accept_queues_enabled,
        socket_accept_queues_sample_interval: parsed.socket_accept_queues_sample_interval,
        gc_dead_namespaces: parsed
            .gc_dead_namespaces
            .unwrap_or(DEFAULT_GC_DEAD_NAMESPACES),
    }
}

struct EnvSourceParser<S>(S);

impl<S> EnvSourceParser<S> {
    fn new(source: S) -> Self {
        Self(source)
    }
}

impl<S: EnvSource> EnvSourceParser<S> {
    fn get_bool(&self, name: &'static str) -> Option<bool> {
        let value = match self.0.get(name) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return None,
            Err(std::env::VarError::NotUnicode(_)) => {
                warn_not_unicode(name);
                return None;
            }
        };
        let value = value.trim();
        if value.is_empty() {
            warn(format_args!(
                "dial9: {name} is blank; expected an explicit boolean value; ignoring"
            ));
            return None;
        }

        match value.to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "y" | "yes" | "on" => Some(true),
            "f" | "false" | "0" | "n" | "no" | "off" => Some(false),
            _ => {
                warn(format_args!(
                    "dial9: {name}={value:?} is invalid; valid values are t,true,1,y,yes,on,f,false,0,n,no,off; ignoring"
                ));
                None
            }
        }
    }

    fn get_positive_u64(&self, name: &'static str) -> Option<u64> {
        let value = match self.0.get(name) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return None,
            Err(std::env::VarError::NotUnicode(_)) => {
                warn_not_unicode(name);
                return None;
            }
        };
        let value = value.trim();
        if value.is_empty() {
            warn(format_args!(
                "dial9: {name} is blank; expected a positive integer; ignoring"
            ));
            return None;
        }

        match value.parse::<u64>() {
            Ok(n) if n > 0 => Some(n),
            _ => {
                warn(format_args!(
                    "dial9: {name}={value:?} is invalid; expected a positive integer; ignoring"
                ));
                None
            }
        }
    }

    fn get_string(&self, name: &'static str) -> Option<String> {
        let value = match self.0.get(name) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return None,
            Err(std::env::VarError::NotUnicode(_)) => {
                warn_not_unicode(name);
                return None;
            }
        };
        let value = value.trim();
        if value.is_empty() {
            warn(format_args!(
                "dial9: {name} is blank; expected a non-empty value; ignoring"
            ));
            return None;
        }
        Some(value.to_string())
    }
}

#[cfg(feature = "worker-s3")]
fn default_service_name() -> String {
    if let Ok(path) = std::env::current_exe()
        && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        && !stem.trim().is_empty()
    {
        return stem.to_string();
    }

    "unknown-service".to_string()
}

fn warn(message: fmt::Arguments<'_>) {
    if tracing::dispatcher::has_been_set() {
        tracing::warn!(target: "dial9_telemetry", "{message}");
    } else {
        eprintln!("{message}");
    }
}

fn error(message: fmt::Arguments<'_>) {
    if tracing::dispatcher::has_been_set() {
        tracing::error!(target: "dial9_telemetry", "{message}");
    } else {
        eprintln!("{message}");
    }
}

fn warn_not_unicode(name: &'static str) {
    warn(format_args!("dial9: {name} is not valid Unicode; ignoring"));
}

#[cfg(feature = "memory-profiling")]
fn build_memory_profiling_config(
    config: ResolvedMemoryProfilingConfig,
) -> dial9_perf_self_profile::memory_profiling::MemoryProfilingConfig {
    dial9_perf_self_profile::memory_profiling::MemoryProfilingConfig::builder()
        .maybe_sample_rate_bytes(config.sample_rate_bytes)
        .maybe_track_liveset(config.track_liveset)
        .build()
}

#[cfg(feature = "worker-s3")]
fn build_s3_config(config: ResolvedS3Config) -> dial9_destinations_s3::S3Config {
    dial9_destinations_s3::S3Config::builder()
        .bucket(config.bucket)
        .service_name(config.service_name.unwrap_or_else(default_service_name))
        .prefix(config.prefix)
        .build()
}

/// Build a recorder and its instrumented Tokio runtime from standard `DIAL9_*`
/// environment variables.
///
/// Hand it straight to the macro: `#[dial9::main(config = dial9::recorder_from_env)]`.
///
/// # Per-process namespace isolation
///
/// On the disk path, segments are written to a per-process subdirectory
/// `{DIAL9_TRACE_DIR}/{boot_id}/`, where `boot_id` is `{4-alpha}-{pid}`
/// (e.g. `qmxz-48291`). This keeps processes that share a trace directory
/// from reading and re-uploading each other's segments. Each process holds
/// an advisory `flock` on `{boot_id}/.lock` for its lifetime; on startup it
/// reclaims any sibling namespace whose lock it can acquire (i.e. the owner
/// has exited). Set `DIAL9_GC_DEAD_NAMESPACES=false` to keep prior runs'
/// directories instead. Handy locally when comparing traces across runs.
///
/// Supported local trace writer variables:
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_ENABLED` | `false` | Master switch for installing telemetry. |
/// | `DIAL9_TRACE_DIR` | `/tmp/dial9-traces` | Directory for rotated trace segments. Set it to a disk-backed directory such as `/var/tmp/dial9-traces` on hosts where `/tmp` is tmpfs (for example Amazon Linux 2023). |
/// | `DIAL9_ROTATION_SECS` | `60` | Rotation period in seconds, measured monotonically from writer start. |
/// | `DIAL9_MAX_DISK_USAGE_MB` | `1024` | Total on-disk trace budget in MiB. |
/// | `DIAL9_MAX_FILE_SIZE_MB` | `min(100, total / 4)` | Per-file trace segment size in MiB. |
/// | `DIAL9_GC_DEAD_NAMESPACES` | `true` | Reclaim dead peers' namespace dirs at startup. |
///
/// Supported runtime variables:
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_TASK_TRACKING_ENABLED` | `true` | Track tasks spawned through dial9 handles. |
/// | `DIAL9_TOKIO_INSTRUMENTATION_ENABLED` | `true` | Install dial9's Tokio runtime hook instrumentation. |
/// | `DIAL9_RUNTIME_NAME` | unset | Human-readable runtime name in trace metadata. |
///
/// Supported S3 variables (`worker-s3` feature required):
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_S3_BUCKET` | unset | Upload sealed trace segments to this bucket. |
/// | `DIAL9_SERVICE_NAME` | binary name | Service name used in S3 keys and metadata. |
/// | `DIAL9_S3_PREFIX` | `dial9-traces` | S3 object key prefix. |
///
/// Supported CPU profiling variables (`cpu-profiling` feature required):
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_CPU_PROFILE_ENABLED` | `true` on Linux with `cpu-profiling`, `false` otherwise | Enable CPU stack sampling. |
/// | `DIAL9_CPU_SAMPLE_HZ` | `99` | CPU sampling frequency in Hz. |
/// | `DIAL9_RECOVER_LEAF_CALLERS` | `false` | On 64-bit Arm, recover each frameless leaf function's immediate caller, so CPU and scheduler profiling do not need `-C force-frame-pointers=yes`. No effect elsewhere. |
/// | `DIAL9_SCHEDULE_PROFILE_ENABLED` | `true` on Linux with `cpu-profiling`, `false` otherwise | Enable per-worker scheduler event capture. Requires the [CPU profiling setup](https://github.com/dial9-rs/dial9/blob/HEAD/dial9-tokio-telemetry/README.md#cpu-profiling-linux-only). |
///
/// Supported memory profiling variables (`memory-profiling` feature required;
/// applications must still install the `Dial9Allocator` from the `memory` module
/// as their `#[global_allocator]`):
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_MEMORY_PROFILE_ENABLED` | `false` | Enable memory allocation sampling. |
/// | `DIAL9_MEMORY_SAMPLE_RATE_BYTES` | `524288` | Mean bytes between sampled allocations. |
/// | `DIAL9_MEMORY_TRACK_LIVESET` | `false` | Track frees for leak detection. |
///
/// Supported process resource usage variables (`process-resource` feature required):
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_PROCESS_RESOURCE_USAGE_ENABLED` | `true` on Unix with `process-resource`, `false` otherwise | Enable process resource usage sampling from `getrusage(RUSAGE_SELF)`. |
/// | `DIAL9_PROCESS_RESOURCE_USAGE_SAMPLE_INTERVAL_MS` | `100` | Sampling interval in milliseconds. |
///
/// Supported socket accept queue variables (`linux-socket` feature required):
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED` | `false` | Enable TCP accept queue snapshots from Linux sock_diag. |
/// | `DIAL9_SOCKET_ACCEPT_QUEUES_SAMPLE_INTERVAL_MS` | `400` | Sampling interval in milliseconds. |
///
/// Supported task dump variables (capture requires the `taskdump` feature,
/// `--cfg tokio_unstable`, Linux on aarch64, x86, or x86_64, and futures
/// spawned through a Dial9 spawner, such as `dial9::spawn`):
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `DIAL9_TASK_DUMP_ENABLED` | `false` | Capture async task dumps at idle yield points. |
/// | `DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS` | `10` | Mean idle duration for task dump sampling. |
///
/// See [`TaskDumpConfig`] for configuration details.
///
/// Missing variables use defaults. Blank, invalid, or non-Unicode values
/// emit a warning and are treated as missing. With `DIAL9_ENABLED` off, or
/// when the trace writer cannot be created, the returned recorder builds a
/// plain Tokio runtime (the failure is logged at `error!`).
///
/// # Errors
///
/// Only if the Tokio runtime cannot be built.
pub fn recorder_from_env() -> io::Result<AttachedRuntime> {
    recorder_from_env_source(&ProcessEnv, |_| {})
}

/// [`recorder_from_env`], plus control over the Tokio runtime it builds.
///
/// `configure` receives the runtime builder (pre-seeded with `enable_all()`) to
/// set worker counts, thread names, and flavor. What gets recorded is still
/// driven entirely by the `DIAL9_*` variables.
///
/// ```no_run
/// #[dial9::main(config = || dial9::recorder_from_env_with(|t| { t.worker_threads(8); }))]
/// async fn main() {
///     /* ... */
/// }
/// ```
pub fn recorder_from_env_with(
    configure: impl FnOnce(&mut tokio::runtime::Builder),
) -> io::Result<AttachedRuntime> {
    recorder_from_env_source(&ProcessEnv, configure)
}

/// Build a recorder and its instrumented Tokio runtime from `DIAL9_*`
/// variables, with the inputs [`recorder_from_env`] fixes supplied in code.
///
/// Every setter is optional, and `recorder_from_env_builder().build()` is
/// [`recorder_from_env`]:
///
/// - [`writer`](RecorderFromEnvBuilder::writer): record into this writer
///   instead of the `DIAL9_TRACE_DIR` disk writer.
/// - [`env`](RecorderFromEnvBuilder::env): read each `DIAL9_*` variable through
///   this lookup instead of the process environment.
/// - [`configure_runtime`](RecorderFromEnvBuilder::configure_runtime): adjust
///   the Tokio runtime builder, as [`recorder_from_env_with`] does.
/// - [`segment_metadata`](RecorderFromEnvBuilder::segment_metadata): stamp
///   entries such as the build version into every segment.
/// - `s3_client`, `s3_client_future` or `try_s3_async` (`worker-s3` feature):
///   upload through this S3 client, or one built asynchronously on the pipeline
///   worker, instead of one built from the default AWS credential chain. The
///   bucket, prefix and service name still come from `DIAL9_S3_*`.
///
/// ```no_run
/// use dial9::MemoryBuffer;
///
/// # fn main() -> std::io::Result<()> {
/// let (recorder, runtime) = dial9::recorder_from_env_builder()
///     // Keep segments in memory rather than in DIAL9_TRACE_DIR.
///     .writer(|| MemoryBuffer::builder().max_total_size(96 * 1024 * 1024).build())
///     // Read MYAPP_DIAL9_ENABLED, MYAPP_DIAL9_S3_BUCKET, ...
///     .env(|name| std::env::var(format!("MYAPP_{name}")))
///     .configure_runtime(|t| {
///         t.worker_threads(4);
///     })
///     .build()?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Only if the Tokio runtime cannot be built, as for [`recorder_from_env`].
#[bon::builder(
    start_fn(name = recorder_from_env_builder, vis = "pub"),
    builder_type(name = RecorderFromEnvBuilder, vis = "pub"),
    state_mod(name = recorder_from_env_builder_state, vis = "pub"),
    finish_fn(name = build, vis = "pub")
)]
fn recorder_from_env_options(
    /// Record into this writer instead of the `DIAL9_TRACE_DIR` disk writer.
    #[builder(setters(vis = "", name = writer_internal))]
    writer: Option<EnvWriter>,
    /// Read each `DIAL9_*` variable through this lookup instead of
    /// [`std::env::var`]. It receives the standard name (for example
    /// `DIAL9_ENABLED`); return [`VarError::NotPresent`] to leave a variable
    /// unset.
    #[builder(setters(vis = "pub", option_fn(vis = "")), with = |env: impl Fn(&str) -> Result<String, VarError> + 'static| LookupEnv(Box::new(env)))]
    env: Option<LookupEnv>,
    /// Adjust the Tokio runtime builder, pre-seeded with `enable_all()`, to set
    /// worker counts, thread names, and flavor.
    #[builder(setters(vis = "pub", option_fn(vis = "")), with = |configure: impl FnOnce(&mut tokio::runtime::Builder) + 'static| Box::new(configure) as ConfigureRuntime)]
    configure_runtime: Option<ConfigureRuntime>,
    /// Stamp these entries into every segment header, for example the build
    /// version or deployment, so each trace file says what produced it. Applies
    /// to the default disk writer and to a supplied one; entries also set on a
    /// supplied writer merge, and the last value for a key wins.
    #[builder(setters(vis = "pub", option_fn(vis = "")), with = |entries: impl IntoIterator<Item = (String, String)>| entries.into_iter().collect())]
    segment_metadata: Option<Vec<(String, String)>>,
    /// The S3 client to upload through, set by `s3_client`, `s3_client_future`
    /// or `try_s3_async`.
    #[cfg(feature = "worker-s3")]
    #[builder(setters(vis = "", name = s3_client_internal))]
    s3_client: Option<S3ClientSource>,
) -> io::Result<AttachedRuntime> {
    let configure = configure_runtime.unwrap_or_else(|| Box::new(|_| {}));
    let inputs = CodeInputs {
        writer,
        segment_metadata: segment_metadata.unwrap_or_default(),
        #[cfg(feature = "worker-s3")]
        s3_client,
    };
    match env {
        Some(env) => recorder_from_env_parts(&env, inputs, configure),
        None => recorder_from_env_parts(&ProcessEnv, inputs, configure),
    }
}

impl<S: recorder_from_env_builder_state::State> RecorderFromEnvBuilder<S> {
    /// Record into the writer `writer` returns instead of the `DIAL9_TRACE_DIR`
    /// disk writer, for example a [`MemoryBuffer`](crate::MemoryBuffer).
    ///
    /// Called once, and only when `DIAL9_ENABLED` is on. An `Err` is logged at
    /// `error!` and runs a plain Tokio runtime, as a disk writer failure does.
    /// The variables that only configure the disk writer (`DIAL9_TRACE_DIR`,
    /// `DIAL9_ROTATION_SECS`, `DIAL9_MAX_DISK_USAGE_MB`,
    /// `DIAL9_MAX_FILE_SIZE_MB`, `DIAL9_GC_DEAD_NAMESPACES`) are ignored, with a
    /// warning when set; configure those on the writer itself.
    pub fn writer<M: BufferMode>(
        self,
        writer: impl FnOnce() -> io::Result<SegmentWriter<M>> + 'static,
    ) -> RecorderFromEnvBuilder<recorder_from_env_builder_state::SetWriter<S>>
    where
        S::Writer: recorder_from_env_builder_state::IsUnset,
    {
        self.writer_internal(EnvWriter(Box::new(move |settings| match writer() {
            Ok(writer) => Some(build_env_recorder(writer, settings)),
            Err(e) => {
                error(format_args!(
                    "dial9: telemetry writer setup failed; falling back to plain tokio runtime: {e}"
                ));
                None
            }
        })))
    }
}

#[cfg(feature = "worker-s3")]
impl<S: recorder_from_env_builder_state::State> RecorderFromEnvBuilder<S> {
    /// Upload through this S3 client (custom credentials, endpoint, or a test
    /// double) instead of one built from the default AWS credential chain.
    /// Uploads still need `DIAL9_S3_BUCKET`; without it the client is unused.
    pub fn s3_client(
        self,
        client: aws_sdk_s3::Client,
    ) -> RecorderFromEnvBuilder<recorder_from_env_builder_state::SetS3Client<S>>
    where
        S::S3Client: recorder_from_env_builder_state::IsUnset,
    {
        self.s3_client_internal(S3ClientSource::Ready(client))
    }

    /// Upload through the S3 client `client_future` builds, for clients that
    /// need `.await` to construct (for example custom credentials through
    /// `aws_config`). The future runs once on the pipeline worker's runtime,
    /// so no application runtime is needed yet; `build` does not wait for it.
    /// Like the recorder builder's
    /// [`with_s3_uploader_client_future`](crate::RecorderS3ClientExt::with_s3_uploader_client_future).
    /// Use [`try_s3_async`](Self::try_s3_async) when construction can fail.
    pub fn s3_client_future<F>(
        self,
        client_future: F,
    ) -> RecorderFromEnvBuilder<recorder_from_env_builder_state::SetS3Client<S>>
    where
        S::S3Client: recorder_from_env_builder_state::IsUnset,
        F: std::future::Future<Output = aws_sdk_s3::Client> + Send + 'static,
    {
        self.try_s3_async(async move { Ok(client_future.await) })
    }

    /// Like [`s3_client_future`](Self::s3_client_future), for construction
    /// that can fail.
    ///
    /// An `Err` applies its [`FailureBehavior`](crate::s3::FailureBehavior):
    /// `disable_dial9()` stops recording, `disable_s3()` keeps recording
    /// without uploads. Same contract as the recorder builder's
    /// [`try_s3_async`](crate::RecorderS3ClientExt::try_s3_async). Uploads
    /// still need `DIAL9_S3_BUCKET`; without it the future is not polled.
    ///
    /// Only one of `s3_client`, `s3_client_future` and `try_s3_async` can be set:
    ///
    /// ```compile_fail
    /// # fn demo(client: aws_sdk_s3::Client) {
    /// let _ = dial9::recorder_from_env_builder()
    ///     .s3_client(client.clone())
    ///     .try_s3_async(async move { Ok(client) });
    /// # }
    /// ```
    pub fn try_s3_async<F>(
        self,
        client_future: F,
    ) -> RecorderFromEnvBuilder<recorder_from_env_builder_state::SetS3Client<S>>
    where
        S::S3Client: recorder_from_env_builder_state::IsUnset,
        F: std::future::Future<
                Output = Result<aws_sdk_s3::Client, dial9_destinations_s3::FailureBehavior>,
            > + Send
            + 'static,
    {
        self.s3_client_internal(S3ClientSource::Future(Box::pin(client_future)))
    }
}

fn recorder_from_env_source(
    env: &impl EnvSource,
    configure: impl FnOnce(&mut tokio::runtime::Builder),
) -> io::Result<AttachedRuntime> {
    recorder_from_env_parts(env, CodeInputs::default(), configure)
}

fn recorder_from_env_parts(
    env: &impl EnvSource,
    inputs: CodeInputs,
    configure: impl FnOnce(&mut tokio::runtime::Builder),
) -> io::Result<AttachedRuntime> {
    let parsed = parse_env_config(env);
    if inputs.writer.is_some() {
        for (name, set) in disk_writer_vars(&parsed) {
            if set {
                warn(format_args!(
                    "dial9: {name} is ignored because the trace writer is supplied in code"
                ));
            }
        }
    }
    let (recorder, runtime_config) = env_recorder(resolve_env_config(parsed), inputs);
    let recorder = recorder.unwrap_or_else(dial9_core::recorder::recorder_disabled);

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    configure(&mut builder);

    let runtime = recorder
        .handle()
        .attach_tokio_runtime(builder, env_tokio_options(runtime_config))?;
    Ok((recorder, runtime))
}

/// Build the enabled recorder from resolved env config, plus the runtime knobs for the Tokio
/// attach. Returns `None` for the recorder when telemetry is off or the writer
/// cannot be created, so the caller runs a plain runtime. A code-supplied
/// writer replaces the env-configured disk writer.
fn env_recorder(
    resolved: ResolvedEnvConfig,
    inputs: CodeInputs,
) -> (Option<Recorder>, RuntimeEnvConfig) {
    let ResolvedEnvConfig {
        enabled,
        trace_dir,
        rotation_period,
        max_total_size,
        max_file_size,
        tokio_instrumentation_enabled,
        task_tracking_enabled,
        runtime_name,
        s3,
        cpu_profile_enabled,
        cpu_sample_hz,
        recover_leaf_callers,
        schedule_profile_enabled,
        memory_profiling,
        task_dump_enabled,
        task_dump_idle_threshold,
        process_resource_usage_enabled,
        process_resource_usage_sample_interval,
        socket_accept_queues_enabled,
        socket_accept_queues_sample_interval,
        gc_dead_namespaces,
    } = resolved;

    let runtime_config = RuntimeEnvConfig {
        tokio_instrumentation_enabled,
        task_tracking_enabled,
        runtime_name,
        cpu_profile_enabled,
        cpu_sample_hz,
        recover_leaf_callers,
        schedule_profile_enabled,
        task_dump_enabled,
        task_dump_idle_threshold,
        process_resource_usage_enabled,
        process_resource_usage_sample_interval,
        socket_accept_queues_enabled,
        socket_accept_queues_sample_interval,
    };

    #[cfg(feature = "memory-profiling")]
    let memory_profiling_config = memory_profiling.map(build_memory_profiling_config);
    #[cfg(not(feature = "memory-profiling"))]
    if memory_profiling.is_some() {
        warn(format_args!(
            "dial9: memory profiling requested but `memory-profiling` feature is not enabled; ignoring"
        ));
    }

    if !enabled {
        return (None, runtime_config);
    }

    let settings = EnvRecorderSettings {
        runtime: &runtime_config,
        segment_metadata: inputs.segment_metadata,
        s3,
        #[cfg(feature = "worker-s3")]
        s3_client: inputs.s3_client,
        #[cfg(feature = "memory-profiling")]
        memory_profiling: memory_profiling_config,
    };

    let recorder = match inputs.writer {
        Some(EnvWriter(build)) => build(settings),
        // Build the disk writer; on failure downgrade to no recorder so a bad trace
        // config runs a plain runtime instead of aborting startup.
        None => match build_env_disk_writer(
            &trace_dir,
            gc_dead_namespaces,
            max_file_size,
            max_total_size,
            rotation_period,
        ) {
            Ok(writer) => Some(build_env_recorder(writer, settings)),
            Err(e) => {
                error(format_args!(
                    "dial9: telemetry writer setup failed; falling back to plain tokio runtime: {e}"
                ));
                None
            }
        },
    };
    (recorder, runtime_config)
}

/// Build the enabled recorder on `writer` with the sources, memory profiling,
/// and S3 upload selected by env config.
fn build_env_recorder<M: BufferMode>(
    writer: SegmentWriter<M>,
    settings: EnvRecorderSettings<'_>,
) -> Recorder {
    let core = dial9_core::recorder::recorder(writer).segment_metadata(settings.segment_metadata);
    #[allow(unused_mut)]
    let mut core = apply_core_sources(core, settings.runtime);

    #[cfg(feature = "memory-profiling")]
    if let Some(config) = settings.memory_profiling {
        core = core.with_memory_profiling(config);
    }

    let uploads = cfg!(feature = "worker-s3") && settings.s3.is_some();
    if discards_segments::<M>(uploads) {
        warn(format_args!(
            "dial9: the in-memory trace writer has no upload target, so recorded segments \
             are discarded; set DIAL9_S3_BUCKET or use the default disk writer"
        ));
    }

    // With S3 configured, sealed segments upload instead of being written back.
    #[cfg(feature = "worker-s3")]
    let core = match (settings.s3, settings.s3_client) {
        (Some(s3), Some(S3ClientSource::Ready(client))) => {
            core.with_s3_uploader_client(build_s3_config(s3), client)
        }
        (Some(s3), Some(S3ClientSource::Future(client_future))) => {
            core.try_s3_async(build_s3_config(s3), client_future)
        }
        (Some(s3), None) => core.with_s3_uploader(build_s3_config(s3)),
        (None, _) => core,
    };
    #[cfg(not(feature = "worker-s3"))]
    let core = {
        if settings.s3.is_some() {
            warn(format_args!(
                "dial9: S3 upload requested but `worker-s3` feature is not enabled; ignoring"
            ));
        }
        core
    };

    core.build()
}

/// Whether sealed segments would be dropped: a memory writer has no write-back
/// stage, so without an uploader nothing consumes them.
fn discards_segments<M: BufferMode>(uploads: bool) -> bool {
    !M::IS_DISK && !uploads
}

/// The Tokio attach options derived from env: runtime name, task tracking,
/// instrumentation toggle, and task dumps.
/// The task-dump settings selected by env config, or `None` when task dumps are
/// off. An unset idle threshold leaves [`TaskDumpConfig`]'s own default.
fn env_task_dump_config(config: &RuntimeEnvConfig) -> Option<TaskDumpConfig> {
    config
        .task_dump_enabled
        .then(|| match config.task_dump_idle_threshold {
            Some(threshold) => TaskDumpConfig::builder().idle_threshold(threshold).build(),
            None => TaskDumpConfig::default(),
        })
}

fn env_tokio_options(config: RuntimeEnvConfig) -> TokioAttachOptions {
    let task_dump_config = env_task_dump_config(&config);

    TokioAttachOptions::builder()
        .maybe_runtime_name(config.runtime_name)
        .tokio_instrumentation_enabled(config.tokio_instrumentation_enabled.unwrap_or(true))
        .task_tracking_enabled(config.task_tracking_enabled)
        .maybe_task_dump_config(task_dump_config)
        .build()
}

fn build_env_disk_writer(
    trace_dir: &Path,
    gc_dead_namespaces: bool,
    max_file_size: Option<u64>,
    max_total_size: u64,
    rotation_period: Option<Duration>,
) -> std::io::Result<SegmentWriter<Disk>> {
    // The namespace resolves the segment directory to `{trace_dir}/{boot_id}/`,
    // which is what the writer's `base_path` wants.
    let namespace = dial9_core::boot_id::setup_namespace(trace_dir, gc_dead_namespaces)?;
    let mut writer = DiskBuffer::builder()
        .base_path(&namespace.dir)
        .maybe_max_file_size(max_file_size)
        .max_total_size(max_total_size)
        .maybe_rotation_period(rotation_period)
        .build()?;
    writer.set_namespace(namespace.boot_id, namespace.lock);
    Ok(writer)
}

/// The CPU profiling config selected by env config.
#[cfg(feature = "cpu-profiling")]
fn cpu_profiling_config(config: &RuntimeEnvConfig) -> dial9_perf_self_profile::CpuProfilingConfig {
    let cpu = dial9_perf_self_profile::CpuProfilingConfig::default();
    match config.cpu_sample_hz {
        Some(hz) => cpu.frequency_hz(hz),
        None => cpu,
    }
    .recover_leaf_callers(config.recover_leaf_callers)
}

/// The scheduler profiling config selected by env config.
#[cfg(feature = "cpu-profiling")]
fn sched_event_config(config: &RuntimeEnvConfig) -> dial9_perf_self_profile::SchedEventConfig {
    dial9_perf_self_profile::SchedEventConfig::default()
        .recover_leaf_callers(config.recover_leaf_callers)
}

/// Register the flush-thread `Source`s (cpu / sched / rusage / socket) selected
/// by env config onto the core recorder builder.
fn apply_core_sources<M: BufferMode>(
    #[allow(unused_mut)] mut core: dial9_core::recorder::RecorderBuilder<M>,
    config: &RuntimeEnvConfig,
) -> dial9_core::recorder::RecorderBuilder<M> {
    #[cfg(feature = "cpu-profiling")]
    {
        if config.cpu_profile_enabled {
            core = core.with_cpu_profiling(cpu_profiling_config(config));
        }
        if config.schedule_profile_enabled {
            core = core.with_sched_events(sched_event_config(config));
        }
    }
    #[cfg(not(feature = "cpu-profiling"))]
    if config.cpu_profile_enabled || config.schedule_profile_enabled {
        warn(format_args!(
            "dial9: CPU/schedule profiling requested but `cpu-profiling` feature is not enabled; ignoring"
        ));
    }

    #[cfg(feature = "process-resource")]
    if config.process_resource_usage_enabled {
        let process_resource_usage_config = match config.process_resource_usage_sample_interval {
            Some(interval) => dial9_perf_self_profile::ProcessResourceUsageConfig::builder()
                .sample_interval(interval)
                .build(),
            None => dial9_perf_self_profile::ProcessResourceUsageConfig::default(),
        };
        core = core.with_process_resource_usage(process_resource_usage_config);
    }
    #[cfg(not(feature = "process-resource"))]
    if config.process_resource_usage_enabled {
        warn(format_args!(
            "dial9: process resource usage requested but `process-resource` feature is not enabled; ignoring"
        ));
    }

    #[cfg(feature = "linux-socket")]
    if config.socket_accept_queues_enabled == Some(true) {
        let socket_accept_queues_config = match config.socket_accept_queues_sample_interval {
            Some(interval) => dial9_perf_self_profile::SocketAcceptQueuesConfig::builder()
                .sample_interval(interval)
                .build(),
            None => dial9_perf_self_profile::SocketAcceptQueuesConfig::default(),
        };
        core = core.with_socket_accept_queues(socket_accept_queues_config);
    }
    #[cfg(not(feature = "linux-socket"))]
    if config.socket_accept_queues_enabled == Some(true) {
        warn(format_args!(
            "dial9: socket accept queues requested but `linux-socket` feature is not enabled; ignoring"
        ));
    }

    core
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;

    use super::*;

    /// A trace dir under a regular file, so creating the namespace directory
    /// fails. Stays unwritable even for root (a nonexistent dir wouldn't, since
    /// root just creates it), which the I/O-downgrade test relies on.
    fn unwritable_trace_dir() -> PathBuf {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").expect("write blocker file");
        // Leak the TempDir so the blocker file outlives the test.
        std::mem::forget(dir);
        blocker.join("traces")
    }

    /// Names of the sources installed on the runtime's recorder, reached through
    /// the public `guard().recorder()` accessor.
    fn source_names(rec: &Recorder) -> Vec<String> {
        rec.shared()
            .expect("enabled recorder")
            .with_sources_mut(|sources| sources.iter().map(|s| s.name().to_string()).collect())
            .expect("sources lock")
    }

    /// Segment metadata contributed by the runtime's sources.
    fn segment_metadata(rec: &Recorder) -> Vec<(String, String)> {
        rec.shared()
            .expect("enabled recorder")
            .with_sources_mut(|sources| {
                let mut out = Vec::new();
                for source in sources.iter_mut() {
                    source.segment_metadata(&mut out);
                }
                out
            })
            .expect("sources lock")
    }

    /// Runtime metadata keys that reached the sealed trace under `root`.
    fn runtime_metadata_keys(root: &std::path::Path) -> Vec<String> {
        let mut keys: Vec<String> = segment_metadata_entries(root)
            .into_keys()
            .filter(|k| k.starts_with("runtime."))
            .collect();
        keys.sort();
        keys
    }

    /// Segment metadata entries that reached the sealed trace under `root`.
    fn segment_metadata_entries(root: &std::path::Path) -> HashMap<String, String> {
        #[derive(serde::Deserialize)]
        #[serde(tag = "event")]
        enum DecodedEvent {
            SegmentMetadataEvent(SegmentMeta),
            #[serde(other)]
            Other,
        }
        #[derive(serde::Deserialize)]
        struct SegmentMeta {
            entries: HashMap<String, String>,
        }

        let mut found = HashMap::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                // Whether a segment is compressed depends on which sources are
                // built in: the default pipeline only runs (and so only gzips)
                // when a source contributes a stage.
                let plain = match dial9_trace_format::decoder::Decoder::new(&bytes) {
                    Some(_) => Some(bytes.clone()),
                    None => {
                        use std::io::Read;
                        let mut out = Vec::new();
                        flate2::read::MultiGzDecoder::new(&bytes[..])
                            .read_to_end(&mut out)
                            .ok()
                            .map(|_| out)
                    }
                };
                let Some(plain) = plain else { continue };
                let Some(mut decoder) = dial9_trace_format::decoder::Decoder::new(&plain) else {
                    continue;
                };
                let _ = decoder.for_each_event(|raw| {
                    if let Ok(DecodedEvent::SegmentMetadataEvent(meta)) = raw.deserialize() {
                        found.extend(meta.entries);
                    }
                });
            }
        }
        found
    }

    #[derive(Default)]
    struct FakeEnv {
        vars: HashMap<String, FakeEnvValue>,
    }

    enum FakeEnvValue {
        Unicode(String),
        NonUnicode,
    }

    impl FakeEnv {
        fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.vars
                .insert(name.into(), FakeEnvValue::Unicode(value.into()));
            self
        }

        fn with_non_unicode(mut self, name: impl Into<String>) -> Self {
            self.vars.insert(name.into(), FakeEnvValue::NonUnicode);
            self
        }
    }

    impl EnvSource for FakeEnv {
        fn get(&self, name: &str) -> Result<String, std::env::VarError> {
            match self.vars.get(name) {
                Some(FakeEnvValue::Unicode(value)) => Ok(value.clone()),
                Some(FakeEnvValue::NonUnicode) => Err(std::env::VarError::NotUnicode(
                    OsString::from("not unicode"),
                )),
                None => Err(std::env::VarError::NotPresent),
            }
        }
    }

    fn enabled_env(dir: &tempfile::TempDir) -> FakeEnv {
        let trace_dir = dir.path().to_str().expect("utf8 tempdir");
        FakeEnv::default()
            .with(ENV_DIAL9_ENABLED, "true")
            .with(ENV_DIAL9_TRACE_DIR, trace_dir)
    }

    #[test]
    fn env_missing_values_are_unset() {
        let parsed = parse_env_config(&FakeEnv::default());

        assert_eq!(parsed.enabled, None);
        assert_eq!(parsed.trace_dir, None);
        assert_eq!(parsed.rotation_period, None);
        assert_eq!(parsed.max_total_size, None);
        assert_eq!(parsed.max_file_size, None);
        assert_eq!(parsed.tokio_instrumentation_enabled, None);
        assert_eq!(parsed.task_tracking_enabled, None);
        assert_eq!(parsed.runtime_name, None);
        assert!(parsed.s3.is_none());
        assert_eq!(parsed.cpu_profile_enabled, None);
        assert_eq!(parsed.cpu_sample_hz, None);
        assert_eq!(parsed.recover_leaf_callers, None);
        assert_eq!(parsed.schedule_profile_enabled, None);
        assert_eq!(parsed.memory_profile_enabled, None);
        assert_eq!(parsed.memory_sample_rate_bytes, None);
        assert_eq!(parsed.memory_track_liveset, None);
        assert_eq!(parsed.task_dump_enabled, None);
        assert_eq!(parsed.task_dump_idle_threshold, None);
        assert_eq!(parsed.process_resource_usage_enabled, None);
        assert_eq!(parsed.process_resource_usage_sample_interval, None);
        assert_eq!(parsed.socket_accept_queues_enabled, None);
        assert_eq!(parsed.socket_accept_queues_sample_interval, None);
        assert_eq!(parsed.gc_dead_namespaces, None);
    }

    #[test]
    fn env_gc_dead_namespaces_parses_and_defaults() {
        let parsed =
            parse_env_config(&FakeEnv::default().with("DIAL9_GC_DEAD_NAMESPACES", "false"));
        assert_eq!(parsed.gc_dead_namespaces, Some(false));

        let resolved = resolve_env_config(parse_env_config(&FakeEnv::default()));
        assert_eq!(resolved.gc_dead_namespaces, DEFAULT_GC_DEAD_NAMESPACES);
    }

    #[test]
    fn env_resolution_applies_only_from_env_owned_defaults() {
        let resolved = resolve_env_config(parse_env_config(&FakeEnv::default()));
        let supported_profiling = cfg!(all(target_os = "linux", feature = "cpu-profiling"));

        assert_eq!(resolved.enabled, DEFAULT_ENABLED);
        assert_eq!(resolved.trace_dir, PathBuf::from(DEFAULT_TRACE_DIR));
        assert_eq!(
            resolved.max_total_size,
            DEFAULT_MAX_DISK_USAGE_MB * BYTES_PER_MIB
        );
        assert_eq!(
            resolved.task_tracking_enabled,
            DEFAULT_TASK_TRACKING_ENABLED
        );
        assert_eq!(resolved.tokio_instrumentation_enabled, None);
        assert_eq!(resolved.cpu_profile_enabled, supported_profiling);
        assert_eq!(resolved.schedule_profile_enabled, supported_profiling);
        assert!(resolved.memory_profiling.is_none());
        assert_eq!(resolved.task_dump_enabled, DEFAULT_TASK_DUMP_ENABLED);
        assert_eq!(
            resolved.process_resource_usage_enabled,
            DEFAULT_PROCESS_RESOURCE_USAGE_ENABLED
        );
        assert_eq!(resolved.socket_accept_queues_enabled, None);

        // Optional config/integrations remain absent unless explicitly requested.
        assert_eq!(resolved.runtime_name, None);
        assert!(resolved.s3.is_none());

        // Delegated defaults remain unset so their underlying config types own them.
        assert_eq!(resolved.max_file_size, None);
        assert_eq!(resolved.rotation_period, None);
        assert_eq!(resolved.cpu_sample_hz, None);
        assert_eq!(resolved.task_dump_idle_threshold, None);
        // Opt-in: off unless asked for.
        assert!(!resolved.recover_leaf_callers);
        assert_eq!(resolved.process_resource_usage_sample_interval, None);
        assert_eq!(resolved.socket_accept_queues_sample_interval, None);
    }

    #[test]
    fn env_parses_trimmed_values() {
        let parsed = parse_env_config(
            &FakeEnv::default()
                .with("DIAL9_ENABLED", " YES ")
                .with("DIAL9_TRACE_DIR", " /var/tmp/dial9 ")
                .with("DIAL9_ROTATION_SECS", "15")
                .with("DIAL9_MAX_DISK_USAGE_MB", "2048"),
        );

        assert_eq!(parsed.enabled, Some(true));
        assert_eq!(parsed.trace_dir, Some(PathBuf::from("/var/tmp/dial9")));
        assert_eq!(parsed.rotation_period, Some(Duration::from_secs(15)));
        assert_eq!(parsed.max_total_size, Some(2048 * 1024 * 1024));
        assert_eq!(parsed.max_file_size, None);
    }

    #[test]
    fn env_parses_runtime_storage_s3_cpu_and_taskdump_values() {
        let parsed = parse_env_config(
            &FakeEnv::default()
                .with("DIAL9_TOKIO_INSTRUMENTATION_ENABLED", "off")
                .with("DIAL9_TASK_TRACKING_ENABLED", "off")
                .with("DIAL9_RUNTIME_NAME", " api-runtime ")
                .with("DIAL9_MAX_FILE_SIZE_MB", "128")
                .with("DIAL9_S3_BUCKET", " traces-bucket ")
                .with("DIAL9_SERVICE_NAME", " checkout ")
                .with("DIAL9_S3_PREFIX", " prod/traces ")
                .with("DIAL9_CPU_PROFILE_ENABLED", "false")
                .with("DIAL9_CPU_SAMPLE_HZ", "199")
                .with("DIAL9_RECOVER_LEAF_CALLERS", "true")
                .with("DIAL9_SCHEDULE_PROFILE_ENABLED", "false")
                .with("DIAL9_MEMORY_PROFILE_ENABLED", "true")
                .with("DIAL9_MEMORY_SAMPLE_RATE_BYTES", "4096")
                .with("DIAL9_MEMORY_TRACK_LIVESET", "true")
                .with("DIAL9_TASK_DUMP_ENABLED", "true")
                .with("DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS", "25")
                .with("DIAL9_PROCESS_RESOURCE_USAGE_ENABLED", "true")
                .with("DIAL9_PROCESS_RESOURCE_USAGE_SAMPLE_INTERVAL_MS", "250")
                .with("DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED", "true")
                .with("DIAL9_SOCKET_ACCEPT_QUEUES_SAMPLE_INTERVAL_MS", "1000"),
        );

        assert_eq!(parsed.tokio_instrumentation_enabled, Some(false));
        assert_eq!(parsed.task_tracking_enabled, Some(false));
        assert_eq!(parsed.runtime_name.as_deref(), Some("api-runtime"));
        assert_eq!(parsed.max_file_size, Some(128 * 1024 * 1024));
        let s3 = parsed.s3.expect("s3 config should be parsed");
        assert_eq!(s3.bucket, "traces-bucket");
        assert_eq!(s3.service_name.as_deref(), Some("checkout"));
        assert_eq!(s3.prefix.as_deref(), Some("prod/traces"));
        assert_eq!(parsed.cpu_profile_enabled, Some(false));
        assert_eq!(parsed.cpu_sample_hz, Some(199));
        assert_eq!(parsed.recover_leaf_callers, Some(true));
        assert_eq!(parsed.schedule_profile_enabled, Some(false));
        assert_eq!(parsed.memory_profile_enabled, Some(true));
        assert_eq!(parsed.memory_sample_rate_bytes, Some(4096));
        assert_eq!(parsed.memory_track_liveset, Some(true));
        assert_eq!(parsed.task_dump_enabled, Some(true));
        assert_eq!(
            parsed.task_dump_idle_threshold,
            Some(Duration::from_millis(25))
        );
        assert_eq!(parsed.process_resource_usage_enabled, Some(true));
        assert_eq!(
            parsed.process_resource_usage_sample_interval,
            Some(Duration::from_millis(250))
        );
        assert_eq!(parsed.socket_accept_queues_enabled, Some(true));
        assert_eq!(
            parsed.socket_accept_queues_sample_interval,
            Some(Duration::from_millis(1000))
        );
    }

    #[test]
    fn env_memory_profiling_resolves_only_when_enabled() {
        let resolved = resolve_env_config(parse_env_config(
            &FakeEnv::default()
                .with("DIAL9_MEMORY_SAMPLE_RATE_BYTES", "4096")
                .with("DIAL9_MEMORY_TRACK_LIVESET", "true"),
        ));
        assert!(
            resolved.memory_profiling.is_none(),
            "memory profiling tuning alone should not enable the source"
        );

        let resolved = resolve_env_config(parse_env_config(
            &FakeEnv::default().with("DIAL9_MEMORY_PROFILE_ENABLED", "true"),
        ));
        let memory = resolved
            .memory_profiling
            .expect("memory profiling should be resolved when explicitly enabled");
        assert_eq!(memory.sample_rate_bytes, None);
        assert_eq!(memory.track_liveset, None);

        let resolved = resolve_env_config(parse_env_config(
            &FakeEnv::default()
                .with("DIAL9_MEMORY_PROFILE_ENABLED", "true")
                .with("DIAL9_MEMORY_SAMPLE_RATE_BYTES", "4096")
                .with("DIAL9_MEMORY_TRACK_LIVESET", "true"),
        ));
        let memory = resolved
            .memory_profiling
            .expect("memory profiling should be resolved when explicitly enabled");
        assert_eq!(memory.sample_rate_bytes, Some(4096));
        assert_eq!(memory.track_liveset, Some(true));
    }

    #[test]
    fn env_allows_s3_bucket_without_service_name() {
        let parsed = parse_env_config(&FakeEnv::default().with("DIAL9_S3_BUCKET", "b"));

        let s3 = parsed.s3.expect("s3 config should be parsed");
        assert_eq!(s3.bucket, "b");
        assert_eq!(s3.service_name, None);
        assert_eq!(s3.prefix, None);
    }

    #[cfg(feature = "worker-s3")]
    #[test]
    fn env_s3_config_defaults_service_name_and_prefix_when_bucket_is_set() {
        let resolved = resolve_env_config(parse_env_config(
            &FakeEnv::default().with("DIAL9_S3_BUCKET", "b"),
        ));
        let s3 = resolved.s3.expect("s3 config should be resolved");
        assert_eq!(s3.prefix, DEFAULT_S3_PREFIX);

        let config = build_s3_config(s3);

        let metadata: HashMap<_, _> = config.as_metadata().collect();
        assert_eq!(metadata.get("bucket"), Some(&"b"));
        assert!(
            metadata
                .get("service_name")
                .is_some_and(|service_name| !service_name.is_empty())
        );
        assert_eq!(metadata.get("prefix"), Some(&DEFAULT_S3_PREFIX));
    }

    #[test]
    fn env_s3_config_preserves_explicit_prefix() {
        let resolved = resolve_env_config(parse_env_config(
            &FakeEnv::default()
                .with("DIAL9_S3_BUCKET", "b")
                .with("DIAL9_S3_PREFIX", "custom-prefix"),
        ));

        let s3 = resolved.s3.expect("s3 config should be resolved");
        assert_eq!(s3.prefix, "custom-prefix");
    }

    #[test]
    fn env_ignores_blank_or_invalid_values() {
        let parsed = parse_env_config(
            &FakeEnv::default()
                .with("DIAL9_ENABLED", "maybe")
                .with("DIAL9_TOKIO_INSTRUMENTATION_ENABLED", "maybe")
                .with("DIAL9_TRACE_DIR", "   ")
                .with("DIAL9_ROTATION_SECS", "0")
                .with("DIAL9_MAX_DISK_USAGE_MB", "wat")
                .with("DIAL9_MAX_FILE_SIZE_MB", "0")
                .with("DIAL9_RUNTIME_NAME", "   ")
                .with("DIAL9_S3_BUCKET", "   ")
                .with("DIAL9_CPU_SAMPLE_HZ", "0")
                .with("DIAL9_MEMORY_PROFILE_ENABLED", "maybe")
                .with("DIAL9_MEMORY_SAMPLE_RATE_BYTES", "0")
                .with("DIAL9_MEMORY_TRACK_LIVESET", "maybe")
                .with("DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS", "wat")
                .with("DIAL9_PROCESS_RESOURCE_USAGE_ENABLED", "maybe")
                .with("DIAL9_PROCESS_RESOURCE_USAGE_SAMPLE_INTERVAL_MS", "0")
                .with("DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED", "maybe")
                .with("DIAL9_SOCKET_ACCEPT_QUEUES_SAMPLE_INTERVAL_MS", "0"),
        );

        assert_eq!(parsed.enabled, None);
        assert_eq!(parsed.tokio_instrumentation_enabled, None);
        assert_eq!(parsed.trace_dir, None);
        assert_eq!(parsed.rotation_period, None);
        assert_eq!(parsed.max_total_size, None);
        assert_eq!(parsed.max_file_size, None);
        assert_eq!(parsed.runtime_name, None);
        assert!(parsed.s3.is_none());
        assert_eq!(parsed.cpu_sample_hz, None);
        assert_eq!(parsed.memory_profile_enabled, None);
        assert_eq!(parsed.memory_sample_rate_bytes, None);
        assert_eq!(parsed.memory_track_liveset, None);
        assert_eq!(parsed.task_dump_idle_threshold, None);
        assert_eq!(parsed.process_resource_usage_enabled, None);
        assert_eq!(parsed.process_resource_usage_sample_interval, None);
        assert_eq!(parsed.socket_accept_queues_enabled, None);
        assert_eq!(parsed.socket_accept_queues_sample_interval, None);
    }

    #[test]
    fn env_treats_non_unicode_values_as_invalid() {
        let parsed = parse_env_config(
            &FakeEnv::default()
                .with_non_unicode("DIAL9_TRACE_DIR")
                .with_non_unicode("DIAL9_ROTATION_SECS"),
        );

        assert_eq!(parsed.trace_dir, None);
        assert_eq!(parsed.rotation_period, None);
    }

    #[test]
    fn env_recorder_builds_disabled_by_default() {
        let (rec, rt) =
            recorder_from_env_source(&FakeEnv::default(), |_| {}).expect("build runtime from env");
        assert!(
            !rec.handle().is_enabled(),
            "an env with DIAL9_ENABLED unset must yield a disabled runtime"
        );
        assert_eq!(rt.block_on(async { 5u32 }), 5);
    }

    #[test]
    fn env_recorder_downgrades_to_disabled_on_writer_io_failure() {
        let trace_dir = unwritable_trace_dir();
        let env = FakeEnv::default().with(ENV_DIAL9_ENABLED, "true").with(
            ENV_DIAL9_TRACE_DIR,
            trace_dir.to_str().expect("utf8 trace dir"),
        );

        let (rec, rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(
            !rec.handle().is_enabled(),
            "writer setup failure must downgrade to a disabled runtime"
        );
        assert_eq!(rt.block_on(async { 42u32 }), 42);
    }

    #[test]
    fn env_recorder_builds_enabled_with_local_trace_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = enabled_env(&dir);

        let (rec, _rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(
            rec.handle().is_enabled(),
            "DIAL9_ENABLED + DIAL9_TRACE_DIR should keep telemetry enabled"
        );
        // With per-process namespace isolation, trace files land in a
        // boot_id subdirectory: {trace_dir}/{boot_id}/trace.0.bin.active
        let has_namespace_dir = std::fs::read_dir(dir.path())
            .expect("trace dir should exist")
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                dial9_core::boot_id::is_valid_boot_id(&name)
                    && entry.path().is_dir()
                    && std::fs::read_dir(entry.path())
                        .into_iter()
                        .flatten()
                        .flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("trace."))
            });
        assert!(
            has_namespace_dir,
            "recorder_from_env should wire DIAL9_TRACE_DIR so trace segments land in <dir>/<boot_id>/"
        );
    }

    #[test]
    fn env_recorder_applies_runtime_name_and_task_dumps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = enabled_env(&dir)
            .with("DIAL9_RUNTIME_NAME", " api-runtime ")
            .with("DIAL9_TASK_DUMP_ENABLED", "true")
            .with("DIAL9_TASK_DUMP_IDLE_THRESHOLD_MS", "25");

        let (rec, rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        // Worker IDs resolve on first poll, so drive one task before shutting
        // down, then read the runtime->worker mapping back off the sealed trace.
        rt.block_on(async { tokio::spawn(async {}).await.expect("spawned task") });
        drop(rt);
        rec.graceful_shutdown(Duration::from_secs(5));

        assert_eq!(
            runtime_metadata_keys(dir.path()),
            vec!["runtime.api-runtime".to_string()],
            "exactly one runtime, named from env, should surface in segment metadata"
        );
        let (_recorder, runtime_config) = env_recorder(
            resolve_env_config(parse_env_config(&env)),
            CodeInputs::default(),
        );
        assert_eq!(
            env_task_dump_config(&runtime_config).map(|c| c.idle_threshold()),
            Some(Duration::from_millis(25)),
            "env config should configure task dumps"
        );
    }

    #[cfg(all(unix, feature = "process-resource"))]
    #[test]
    fn env_recorder_enables_process_resource_usage_by_default_on_unix() {
        let dir = tempfile::tempdir().expect("temporary trace directory should be created");
        let env = enabled_env(&dir);

        let (rec, _rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(
            source_names(&rec)
                .iter()
                .any(|name| name == "process_resource_usage"),
            "recorder_from_env should enable process resource usage by default on Unix"
        );
    }

    #[cfg(all(unix, feature = "process-resource"))]
    #[test]
    fn env_recorder_can_disable_process_resource_usage() {
        let dir = tempfile::tempdir().expect("temporary trace directory should be created");
        let env = enabled_env(&dir).with("DIAL9_PROCESS_RESOURCE_USAGE_ENABLED", "false");

        let (rec, _rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(
            source_names(&rec)
                .iter()
                .all(|name| name != "process_resource_usage"),
            "explicit env opt-out should disable process resource usage"
        );
    }

    #[cfg(all(target_os = "linux", feature = "linux-socket"))]
    #[test]
    fn env_recorder_does_not_with_socket_accept_queues_by_default() {
        let dir = tempfile::tempdir().expect("temporary trace directory should be created");
        let env = enabled_env(&dir);

        let (rec, _rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(
            source_names(&rec)
                .iter()
                .all(|name| name != "socket_accept_queues"),
            "recorder_from_env should leave socket accept queues disabled by default"
        );
    }

    #[cfg(all(target_os = "linux", feature = "linux-socket"))]
    #[test]
    fn env_recorder_can_with_socket_accept_queues() {
        let dir = tempfile::tempdir().expect("temporary trace directory should be created");
        let env = enabled_env(&dir).with("DIAL9_SOCKET_ACCEPT_QUEUES_ENABLED", "true");

        let (rec, _rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(
            source_names(&rec)
                .iter()
                .any(|name| name == "socket_accept_queues"),
            "explicit env opt-in should enable socket accept queues"
        );
    }

    #[test]
    fn env_recorder_can_disable_tokio_instrumentation_without_disabling_telemetry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = enabled_env(&dir).with("DIAL9_TOKIO_INSTRUMENTATION_ENABLED", "false");

        let (rec, rt) = recorder_from_env_source(&env, |_| {}).expect("build runtime from env");
        assert!(rec.handle().is_enabled(), "telemetry should remain enabled");
        let runtime_meta = segment_metadata(&rec);
        assert!(
            !runtime_meta.iter().any(|(k, _)| k.starts_with("runtime.")),
            "no Tokio runtime metadata should be present when Tokio instrumentation is disabled"
        );
        assert!(
            !rt.block_on(async { crate::core::current_handle().is_enabled() }),
            "Dial9Handle::current() should remain inert without Tokio hooks"
        );
    }

    /// A `RecorderFromEnvBuilder::env` lookup over fixed values.
    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Result<String, VarError> + 'static {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| vars.get(name).cloned().ok_or(VarError::NotPresent)
    }

    fn memory_writer() -> io::Result<crate::MemoryBuffer> {
        crate::MemoryBuffer::new(1024 * 1024)
    }

    #[test]
    fn builder_records_into_supplied_writer_instead_of_trace_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let trace_dir = dir.path().to_str().expect("utf8 tempdir").to_string();

        let (rec, rt) = recorder_from_env_builder()
            .env(lookup(&[
                (ENV_DIAL9_ENABLED, "true"),
                (ENV_DIAL9_TRACE_DIR, &trace_dir),
            ]))
            .writer(memory_writer)
            .build()
            .expect("build runtime from env");
        rt.block_on(async { tokio::spawn(async {}).await.expect("spawned task") });

        assert!(
            rec.handle().is_enabled(),
            "the supplied writer should record"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("trace dir").count(),
            0,
            "nothing should be written to DIAL9_TRACE_DIR when a writer is supplied"
        );
    }

    #[test]
    fn builder_does_not_build_writer_when_disabled() {
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_called = called.clone();

        let (rec, rt) = recorder_from_env_builder()
            .env(lookup(&[]))
            .writer(move || {
                writer_called.store(true, std::sync::atomic::Ordering::SeqCst);
                memory_writer()
            })
            .build()
            .expect("build runtime from env");

        assert!(!rec.handle().is_enabled());
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "the writer should only be built when DIAL9_ENABLED is on"
        );
        assert_eq!(rt.block_on(async { 7u32 }), 7);
    }

    #[test]
    fn builder_downgrades_to_disabled_when_supplied_writer_fails() {
        let (rec, rt) = recorder_from_env_builder()
            .env(lookup(&[(ENV_DIAL9_ENABLED, "true")]))
            .writer(|| Err::<crate::MemoryBuffer, _>(io::Error::other("no writer")))
            .build()
            .expect("a writer failure should not fail the runtime build");

        assert!(!rec.handle().is_enabled());
        assert_eq!(rt.block_on(async { 42u32 }), 42);
    }

    #[rstest::rstest]
    #[case::enabled(&[("MYAPP_DIAL9_ENABLED", "yes")], true)]
    #[case::disabled(&[("MYAPP_DIAL9_ENABLED", "off")], false)]
    #[case::standard_name_is_not_read(&[(ENV_DIAL9_ENABLED, "true")], false)]
    #[case::unset(&[], false)]
    fn builder_reads_variables_through_the_lookup(
        #[case] vars: &[(&str, &str)],
        #[case] want_enabled: bool,
    ) {
        let vars = lookup(vars);
        let (rec, _rt) = recorder_from_env_builder()
            .env(move |name| vars(&format!("MYAPP_{name}")))
            .writer(memory_writer)
            .build()
            .expect("build runtime from env");

        assert_eq!(rec.handle().is_enabled(), want_enabled);
    }

    #[test]
    fn builder_stamps_segment_metadata_with_the_default_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let trace_dir = dir.path().to_str().expect("utf8 tempdir").to_string();

        let (rec, rt) = recorder_from_env_builder()
            .env(lookup(&[
                (ENV_DIAL9_ENABLED, "true"),
                (ENV_DIAL9_TRACE_DIR, &trace_dir),
            ]))
            .segment_metadata([("build.version".to_string(), "1.2.3".to_string())])
            .build()
            .expect("build runtime from env");
        rt.block_on(async { tokio::spawn(async {}).await.expect("spawned task") });
        drop(rt);
        rec.graceful_shutdown(Duration::from_secs(5));

        assert_eq!(
            segment_metadata_entries(dir.path())
                .get("build.version")
                .map(String::as_str),
            Some("1.2.3"),
            "segment_metadata should reach the sealed segment"
        );
    }

    #[test]
    fn builder_configures_the_runtime() {
        let (_rec, rt) = recorder_from_env_builder()
            .env(lookup(&[]))
            .configure_runtime(|t| {
                t.worker_threads(3);
            })
            .build()
            .expect("build runtime from env");

        assert_eq!(rt.metrics().num_workers(), 3);
    }

    #[cfg(all(unix, feature = "process-resource"))]
    #[test]
    fn builder_registers_env_sources_on_supplied_writer() {
        let (rec, _rt) = recorder_from_env_builder()
            .env(lookup(&[(ENV_DIAL9_ENABLED, "true")]))
            .writer(memory_writer)
            .build()
            .expect("build runtime from env");

        assert!(
            source_names(&rec)
                .iter()
                .any(|name| name == "process_resource_usage"),
            "env-selected sources should be registered on a supplied writer"
        );
    }

    /// An in-memory S3 that records the key of every `PutObject`. It keeps no
    /// files, so unlike `s3s-fs` it does not fail on long keys: s3s-fs writes a
    /// sidecar named after the base64-encoded key, and a long hostname in the
    /// default key layout pushes that name past the 255-byte filename limit.
    #[cfg(feature = "worker-s3")]
    #[derive(Clone, Default)]
    struct MemoryS3 {
        keys: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[cfg(feature = "worker-s3")]
    impl MemoryS3 {
        fn uploaded_keys(&self) -> Vec<String> {
            self.keys.lock().expect("keys lock").clone()
        }
    }

    #[cfg(feature = "worker-s3")]
    #[async_trait::async_trait]
    impl s3s::S3 for MemoryS3 {
        async fn head_bucket(
            &self,
            _request: s3s::S3Request<s3s::dto::HeadBucketInput>,
        ) -> s3s::S3Result<s3s::S3Response<s3s::dto::HeadBucketOutput>> {
            Ok(s3s::S3Response::new(s3s::dto::HeadBucketOutput {
                bucket_region: Some("us-east-1".into()),
                ..Default::default()
            }))
        }

        async fn put_object(
            &self,
            request: s3s::S3Request<s3s::dto::PutObjectInput>,
        ) -> s3s::S3Result<s3s::S3Response<s3s::dto::PutObjectOutput>> {
            self.keys
                .lock()
                .expect("keys lock")
                .push(request.input.key.clone());
            Ok(s3s::S3Response::new(s3s::dto::PutObjectOutput::default()))
        }
    }

    /// An S3 client backed by `store`.
    #[cfg(feature = "worker-s3")]
    fn fake_s3_client(store: &MemoryS3) -> aws_sdk_s3::Client {
        let mut service = s3s::service::S3ServiceBuilder::new(store.clone());
        service.set_auth(s3s::auth::SimpleAuth::from_single("test", "test"));
        let transport: s3s_aws::Client = service.build().into();
        aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version_latest()
                .credentials_provider(aws_sdk_s3::config::Credentials::new(
                    "test", "test", None, None, "test",
                ))
                .region(aws_sdk_s3::config::Region::new("us-east-1"))
                .http_client(transport)
                .force_path_style(true)
                .build(),
        )
    }

    /// Whether `store` received a segment under the default S3 prefix.
    #[cfg(feature = "worker-s3")]
    fn uploaded_a_segment(store: &MemoryS3) -> bool {
        store.uploaded_keys().iter().any(|key| {
            key.starts_with(&format!("{DEFAULT_S3_PREFIX}/")) && key.ends_with(".bin.gz")
        })
    }

    #[cfg(feature = "worker-s3")]
    #[test]
    fn builder_uploads_through_supplied_s3_client() {
        let store = MemoryS3::default();

        let (rec, rt) = recorder_from_env_builder()
            .env(lookup(&[
                (ENV_DIAL9_ENABLED, "true"),
                (ENV_DIAL9_S3_BUCKET, "test-bucket"),
                (ENV_DIAL9_SERVICE_NAME, "test-svc"),
            ]))
            .writer(memory_writer)
            .s3_client(fake_s3_client(&store))
            .build()
            .expect("build runtime from env");
        rt.block_on(async { tokio::spawn(async {}).await.expect("spawned task") });
        drop(rt);
        rec.graceful_shutdown(Duration::from_secs(5));

        assert!(
            uploaded_a_segment(&store),
            "the sealed segment should upload through the supplied client"
        );
    }

    #[cfg(feature = "worker-s3")]
    #[rstest::rstest]
    #[case::infallible(false)]
    #[case::fallible(true)]
    fn builder_uploads_through_an_async_s3_client(#[case] fallible: bool) {
        let store = MemoryS3::default();
        let client = fake_s3_client(&store);

        let builder = recorder_from_env_builder()
            .env(lookup(&[
                (ENV_DIAL9_ENABLED, "true"),
                (ENV_DIAL9_S3_BUCKET, "test-bucket"),
                (ENV_DIAL9_SERVICE_NAME, "test-svc"),
            ]))
            .writer(memory_writer);
        let builder = if fallible {
            builder.try_s3_async(async move { Ok(client) })
        } else {
            builder.s3_client_future(async move { client })
        };
        let (rec, rt) = builder.build().expect("build runtime from env");
        rt.block_on(async { tokio::spawn(async {}).await.expect("spawned task") });
        drop(rt);
        rec.graceful_shutdown(Duration::from_secs(5));

        assert!(
            uploaded_a_segment(&store),
            "the sealed segment should upload through the client the future built"
        );
    }

    #[cfg(feature = "worker-s3")]
    #[test]
    fn builder_disables_recording_when_the_async_s3_client_fails() {
        let (rec, rt) = recorder_from_env_builder()
            .env(lookup(&[
                (ENV_DIAL9_ENABLED, "true"),
                (ENV_DIAL9_S3_BUCKET, "test-bucket"),
            ]))
            .writer(memory_writer)
            .try_s3_async(async { Err(crate::s3::FailureBehavior::disable_dial9()) })
            .build()
            .expect("build runtime from env");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while rec.handle().is_enabled() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !rec.handle().is_enabled(),
            "disable_dial9 should stop recording"
        );
        drop(rt);
        rec.graceful_shutdown(Duration::ZERO);
    }

    #[rstest::rstest]
    #[case::trace_dir(ENV_DIAL9_TRACE_DIR, "/var/tmp/dial9")]
    #[case::rotation(ENV_DIAL9_ROTATION_SECS, "30")]
    #[case::max_disk_usage(ENV_DIAL9_MAX_DISK_USAGE_MB, "64")]
    #[case::max_file_size(ENV_DIAL9_MAX_FILE_SIZE_MB, "8")]
    #[case::gc_dead_namespaces(ENV_DIAL9_GC_DEAD_NAMESPACES, "false")]
    fn disk_writer_vars_reports_only_the_set_variable(
        #[case] name: &'static str,
        #[case] value: &str,
    ) {
        let parsed = parse_env_config(&FakeEnv::default().with(name, value));
        let set: Vec<_> = disk_writer_vars(&parsed)
            .into_iter()
            .filter_map(|(var, set)| set.then_some(var))
            .collect();
        assert_eq!(set, vec![name]);
    }

    #[rstest::rstest]
    #[case::memory_without_upload(false, false, true)]
    #[case::memory_with_upload(false, true, false)]
    #[case::disk_without_upload(true, false, false)]
    #[case::disk_with_upload(true, true, false)]
    fn discards_segments_only_for_a_memory_writer_without_upload(
        #[case] disk: bool,
        #[case] uploads: bool,
        #[case] want: bool,
    ) {
        let got = if disk {
            discards_segments::<dial9_core::buffer::Disk>(uploads)
        } else {
            discards_segments::<dial9_core::buffer::Memory>(uploads)
        };
        assert_eq!(got, want);
    }

    #[test]
    fn disk_writer_vars_reports_nothing_for_an_empty_env() {
        let parsed = parse_env_config(&FakeEnv::default());
        assert!(disk_writer_vars(&parsed).iter().all(|(_, set)| !set));
    }

    /// `DIAL9_RECOVER_LEAF_CALLERS` must survive resolving and reach both the
    /// CPU and the scheduler config. Their fields are private to
    /// `dial9-perf-self-profile`, so this reads them through `Debug`.
    #[cfg(feature = "cpu-profiling")]
    #[rstest::rstest]
    #[case::set_true(Some("true"), true)]
    #[case::set_false(Some("false"), false)]
    #[case::unset(None, false)]
    fn recover_leaf_callers_reaches_the_cpu_and_sched_configs(
        #[case] value: Option<&str>,
        #[case] want: bool,
    ) {
        let env = match value {
            Some(v) => FakeEnv::default().with("DIAL9_RECOVER_LEAF_CALLERS", v),
            None => FakeEnv::default(),
        };
        let resolved = resolve_env_config(parse_env_config(&env));
        assert_eq!(resolved.recover_leaf_callers, want);

        // `DIAL9_ENABLED` is unset, so no recorder is built.
        let (_recorder, runtime) = env_recorder(resolved, CodeInputs::default());
        let expected = format!("recover_leaf_callers: {want}");
        for config in [
            format!("{:?}", cpu_profiling_config(&runtime)),
            format!("{:?}", sched_event_config(&runtime)),
        ] {
            assert!(config.contains(&expected), "{config}");
        }
    }
}
