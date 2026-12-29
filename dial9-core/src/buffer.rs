#![deny(clippy::arithmetic_side_effects)]

use dial9_trace_format::encoder::{Encoder, RawEncoder};

use crate::clock::clock_pair;
use crate::collector::Batch;
use crate::format::{ClockSyncEvent, SegmentMetadataEvent};
use crate::fs::{ActiveHandle, Fs, RemoveReason};
use crate::primitives::fs;
use crate::rate_limit::rate_limited;
use crate::sealed::SegmentRef;
use std::collections::VecDeque;
use std::io::BufWriter;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use metrique_timesource::time_source;

mod mode_sealed {
    pub trait Sealed {}
}

/// Marker trait for `SegmentWriter`'s backend mode. Sealed: only [`Disk`]
/// and [`Memory`] implement it.
pub trait BufferMode: mode_sealed::Sealed + Send + 'static {
    /// Whether the writer mode is disk-backed.
    const IS_DISK: bool;
}

/// Disk-backed mode (default).
#[derive(Debug)]
#[non_exhaustive]
pub struct Disk;
/// In-memory mode.
#[derive(Debug)]
#[non_exhaustive]
pub struct Memory;

impl mode_sealed::Sealed for Disk {}
impl mode_sealed::Sealed for Memory {}
impl BufferMode for Disk {
    const IS_DISK: bool = true;
}
impl BufferMode for Memory {
    const IS_DISK: bool = false;
}

/// Alias for the disk-backed writer (the default mode).
pub type DiskBuffer = SegmentWriter<Disk>;
/// Alias for the in-memory writer.
pub type MemoryBuffer = SegmentWriter<Memory>;

/// Segment-metadata key carrying the crates.io version of
/// `dial9-tokio-telemetry`. Populated by default, any user-supplied entry with
/// this key take precedence.
const DIAL9_VERSION_KEY: &str = "dial9.dial9-tokio-telemetry.version";

/// Compile-time value for `DIAL9_VERSION_KEY`.
const DIAL9_VERSION_VALUE: &str = env!("CARGO_PKG_VERSION");

/// Segment-metadata key carrying the logical CPU capacity available to the
/// process. Populated by default when the platform can report it.
const PROCESS_AVAILABLE_PARALLELISM_KEY: &str = "process.available_parallelism";

/// Seal-time segment-metadata key, `false` when the segment is incomplete.
///
/// An incomplete segment is missing events that were still buffered when it was
/// sealed, holds events belonging to its predecessor, or both.
const SEGMENT_COMPLETE_KEY: &str = "segment.complete";

/// Whether a rotation drained thread-local buffers before sealing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SealKind {
    /// The flush loop drained thread-local buffers first.
    Drained,
    /// The segment crossed `max_file_size` mid-write.
    Overflow,
}

impl SealKind {
    fn is_clean(self) -> bool {
        matches!(self, SealKind::Drained)
    }
}

#[derive(Clone)]
struct SegmentMetadata {
    entries: Vec<(String, String)>,
}

impl Default for SegmentMetadata {
    fn default() -> Self {
        let mut entries = vec![(
            DIAL9_VERSION_KEY.to_string(),
            DIAL9_VERSION_VALUE.to_string(),
        )];
        match std::thread::available_parallelism() {
            Ok(parallelism) => entries.push((
                PROCESS_AVAILABLE_PARALLELISM_KEY.to_string(),
                parallelism.get().to_string(),
            )),
            Err(e) => rate_limited!(Duration::from_secs(60), {
                tracing::warn!("failed to read process available parallelism: {e}");
            }),
        }
        Self { entries }
    }
}

impl SegmentMetadata {
    /// Build segment metadata from user-supplied entries on top of the default
    /// `dial9.dial9-tokio-telemetry.version` key. User entries with the same key override the default.
    fn new(user_entries: Vec<(String, String)>) -> Self {
        let mut s = Self::default();
        s.merge(user_entries.into_iter());
        s
    }

    /// Merge incoming entries with existing ones. Incoming entries take priority
    /// on key conflict; existing entries with keys not in the incoming set are preserved.
    /// Returns `true` if the resulting entries differ from the previous state.
    ///
    /// The "unchanged -> no rewrite" detection (`merged == self.entries`) is a
    /// positional `Vec` compare. A source re-emitting the same entries is only
    /// deduped to a no-op if it emits them in a stable order across calls, so
    /// every `Source::segment_metadata` MUST produce a deterministic order. A
    /// nondeterministic iteration order (e.g. iterating a `HashMap`) would
    /// reorder `merged`, fail this compare, and rewrite segment metadata on
    /// every change-cycle.
    fn merge(&mut self, entries: impl Iterator<Item = (String, String)>) -> bool {
        let mut merged: Vec<(String, String)> = entries.collect();
        for (k, v) in &self.entries {
            if !merged.iter().any(|(mk, _)| mk == k) {
                merged.push((k.clone(), v.clone()));
            }
        }
        if merged == self.entries {
            return false;
        }
        self.entries = merged;
        true
    }
}

/// Default rotation period: 1 minute.
const DEFAULT_ROTATION_PERIOD: Duration = Duration::from_secs(60);

/// Thread-local drain cadence, capped at 30 seconds and never slower than rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrainInterval(Duration);

impl DrainInterval {
    /// Default maximum interval between thread-local buffer drains.
    const MAX: Self = Self(Duration::from_secs(30));

    fn new(rotation_period: Duration) -> Self {
        Self(rotation_period.min(Self::MAX.0))
    }

    fn next(self, now: Instant) -> Instant {
        now.checked_add(self.0)
            .expect("a drain deadline at most 30 seconds away must be representable")
    }
}

/// Default lower bound on the adapted rotation period.
const DEFAULT_MIN_ROTATION_PERIOD: Duration = Duration::from_secs(5);

/// Percentage of `max_file_size` a segment aims for when the config leaves
/// [`AdaptiveRotationConfig::target_bytes`] unset.
const ROTATION_TARGET_PERCENT: u64 = 80;
const _: () = assert!(ROTATION_TARGET_PERCENT <= 100);

/// Maximum factor the rotation period may grow by in one rotation.
const ROTATION_GROWTH_FACTOR: u32 = 2;

/// Default segment filename stem for rotating writers. Segments are then
/// `trace.0.bin`, `trace.1.bin`, and so on inside the configured directory.
const SEGMENT_STEM: &str = "trace";

const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Hard cap on the builder-derived per-file size, regardless of the total
/// disk budget. Time-based rotation should fire first under normal load;
/// this cap keeps individual segments small enough to remain manageable.
const MAX_FILE_SIZE_CAP: u64 = 100 * BYTES_PER_MIB;

/// Default per-file rotation threshold derived from the total disk budget.
/// Picks a quarter of the budget so a single segment never dominates
/// retention, capped at 100 MiB.
fn derive_max_file_size(max_total_size: u64) -> u64 {
    (max_total_size / 4).min(MAX_FILE_SIZE_CAP)
}

/// Whether `path` is on a tmpfs mount, where written segments are held in RAM.
#[cfg(target_os = "linux")]
fn is_tmpfs(path: &Path) -> std::io::Result<bool> {
    // An empty base path means the current directory; `statfs("")` is ENOENT.
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let stat = rustix::fs::statfs(path)?;
    // TMPFS_MAGIC from linux/magic.h. Untyped so it matches `f_type` on every target.
    Ok(stat.f_type as u64 == 0x0102_1994)
}

/// Sets the rotation period from the observed byte rate, so segments land near
/// a target size and stay under `max_file_size`. Opt in with
/// `adaptive_rotation` on [`DiskBuffer::builder`] or [`MemoryBuffer::builder`].
///
/// The period starts at `min_period` and grows toward `max_period` as the
/// observed rate allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveRotationConfig {
    min_period: Duration,
    max_period: Option<Duration>,
    target_bytes: Option<u64>,
}

impl Default for AdaptiveRotationConfig {
    fn default() -> Self {
        Self {
            min_period: DEFAULT_MIN_ROTATION_PERIOD,
            max_period: None,
            target_bytes: None,
        }
    }
}

impl AdaptiveRotationConfig {
    /// Shortest period to adapt to. Every rotation drains all registered
    /// thread-local buffers, so this bounds that cost. Defaults to 5s.
    pub fn min_period(mut self, period: Duration) -> Self {
        self.min_period = period;
        self
    }

    /// Longest period to adapt to. Defaults to the writer's `rotation_period`.
    pub fn max_period(mut self, period: Duration) -> Self {
        self.max_period = Some(period);
        self
    }

    /// Bytes each segment aims for. Defaults to 80% of `max_file_size`, leaving
    /// room for a rate that rises within a segment.
    pub fn target_bytes(mut self, bytes: u64) -> Self {
        self.target_bytes = Some(bytes);
        self
    }
}

/// A writer that rotates trace segments to bound resource usage and time.
/// Generic over backend: use [`DiskBuffer`] (files) or [`MemoryBuffer`].
///
/// Rotation triggers when *either* condition is met:
/// - `rotation_period`: this much monotonic time has elapsed since the writer
///   (or the previous rotation) started (default: 1 minute)
/// - `max_file_size`: the active segment exceeds this many bytes
///
/// Timed rotation runs through the flush loop, which drains thread-local buffers
/// before the segment is sealed, so each segment holds a clean, non-overlapping
/// time window. A segment that crosses `max_file_size` is sealed immediately,
/// without a drain. It is missing events that were still buffered, and the
/// segment after it carries them.
///
/// [`AdaptiveRotationConfig`] keeps segments off that second path: the period
/// tracks the observed byte rate so segments land near a target size, and the
/// drain interval follows it, keeping buffered events from aging past the
/// segment they belong to. Off by default.
///
/// When using [`DiskBuffer::builder`] without specifying `max_file_size`, it
/// defaults to `min(100 MiB, max_total_size / 4)` on disk.
///
/// `max_total_size` is the retention budget across closed segments. The
/// oldest segments are dropped once the total exceeds this budget.
///
/// The trace lives in a directory (`dir`); disk segments are named
/// `{dir}/{stem}.0.bin`, `{dir}/{stem}.1.bin`, etc., each a self-contained
/// trace with its own header. Rotating writers use the stem `trace`;
/// [`single_file`](Self::single_file) takes the stem from the given file name.
pub struct SegmentWriter<Mode: BufferMode = Disk> {
    /// Directory the segments live in.
    dir: PathBuf,
    /// Segment filename stem, e.g. `trace` for `trace.0.bin`.
    stem: String,
    max_file_size: u64,
    max_total_size: u64,
    /// How often to rotate based on monotonic time. `Duration::MAX` disables
    /// time-based rotation (used by `single_file()`), as does a period whose
    /// deadline is unrepresentable.
    rotation_period: Duration,
    /// The next monotonic instant at which time-based rotation should fire,
    /// or `None` if time-based rotation is disabled.
    next_rotation_time: Option<Instant>,
    /// Tracks (seg_ref, size) of closed segments oldest-first for disk eviction.
    /// Always empty in memory mode (eviction handled by the memory backend).
    closed_files: VecDeque<(SegmentRef, u64)>,
    /// Path of the currently active (being-written) segment.
    /// Used as a HashMap key in memory mode; a real path in disk mode.
    active_path: PathBuf,
    state: WriterState,
    /// Nonzero successor of the active segment's index.
    next_index: NonZeroU32,
    /// Metadata written at the start of each segment. Updated by the flush
    /// thread to include runtime names alongside any user-provided entries.
    segment_metadata: SegmentMetadata,
    /// Events silently dropped because the writer was finished/stopped.
    dropped_events: u64,
    /// How segments have been sealed so far, reported on the flush metrics.
    seals: crate::metrics::SealCounts,
    /// Whether any real (non-metadata) events have been written to the current segment.
    /// Reset on rotation; used by `finalize()` to avoid sealing empty segments.
    has_real_events: bool,
    /// Metadata changed since the last seal. A final snapshot can be useful
    /// even when the last event batch already triggered rotation.
    metadata_changed_since_seal: bool,
    /// Byte-rate adaptation settings. `None` holds the period fixed at
    /// `rotation_period`.
    adaptive_rotation: Option<AdaptiveRotationConfig>,
    /// The period in force. Equal to `rotation_period` unless `adaptive_rotation` is set,
    /// in which case it starts at the configured minimum and grows from there.
    current_period: Duration,
    /// When the active segment was opened, for the byte-rate estimate.
    segment_started_at: Instant,
    /// How the preceding segment was sealed, recorded into this one.
    prior_seal_kind: SealKind,
    /// Next monotonic instant at which `should_drain()` returns true.
    next_drain_time: Instant,
    /// Unified filesystem/channel abstraction.
    fs: Arc<Fs>,
    boot_id: Option<String>,
    /// Shared with the worker thread, which outlives the writer during a shutdown
    /// drain: the namespace stays locked until both are gone.
    _namespace_lock: Option<Arc<std::fs::File>>,
    _mode: PhantomData<Mode>,
}

impl<M: BufferMode> std::fmt::Debug for SegmentWriter<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentWriter")
            .field("dir", &self.dir)
            .field("stem", &self.stem)
            .field("max_file_size", &self.max_file_size)
            .field("max_total_size", &self.max_total_size)
            .finish_non_exhaustive()
    }
}

// the write side is obviously larger than the `Finished` size so clippy warns on this
// but we don't want to force going through a pointer every time we want to write.
#[allow(clippy::large_enum_variant)]
enum WriterState {
    /// Writer is open and events can be written
    Active {
        writer: RawEncoder<BufWriter<ActiveHandle>>,
        need_metadata: bool,
    },

    /// Writer has been finalized or stopped — no encoder, no fd, no writes.
    Finished,
}

#[bon::bon]
impl SegmentWriter<Disk> {
    /// Create a `DiskBufferBuilder` for advanced configuration.
    ///
    /// When `max_file_size` is omitted, it defaults to
    /// `min(100 MiB, max_total_size / 4)`.
    #[builder(builder_type = DiskBufferBuilder, finish_fn = build)]
    pub fn builder(
        /// Directory for trace segments. Use disk-backed storage: on tmpfs (such as
        /// `/tmp` on Amazon Linux 2023) segments are held in RAM. A warning is logged
        /// when the directory is on tmpfs.
        base_path: impl Into<PathBuf>,
        /// Per-file rotation threshold in bytes. Defaults to
        /// `min(100 MiB, max_total_size / 4)` when not set.
        max_file_size: Option<u64>,
        max_total_size: u64,
        /// How often to rotate, measured in monotonic time since the writer
        /// (or the previous rotation) started. Defaults to 60 seconds.
        /// `Duration::MAX` or an unrepresentable deadline disables time-based rotation.
        rotation_period: Option<Duration>,
        /// Set the rotation period from the observed byte rate. Off by
        /// default; see [`AdaptiveRotationConfig`].
        adaptive_rotation: Option<AdaptiveRotationConfig>,
        segment_metadata: Option<Vec<(String, String)>>,
    ) -> std::io::Result<Self> {
        Self::create(
            base_path,
            max_file_size.unwrap_or_else(|| derive_max_file_size(max_total_size)),
            max_total_size,
            rotation_period.unwrap_or(DEFAULT_ROTATION_PERIOD),
            adaptive_rotation,
            segment_metadata
                .map(SegmentMetadata::new)
                .unwrap_or_default(),
        )
    }

    fn create(
        base_path: impl Into<PathBuf>,
        max_file_size: u64,
        max_total_size: u64,
        rotation_period: Duration,
        adaptive_rotation: Option<AdaptiveRotationConfig>,
        segment_metadata: SegmentMetadata,
    ) -> std::io::Result<Self> {
        if rotation_period == Duration::from_secs(0) {
            return Err(std::io::Error::other("Rotation period must not be zero"));
        }
        // The trace is a directory of `{stem}.{index}.bin` segments.
        let dir = base_path.into();
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(&dir)?;
        }
        // One-time startup check, so no rate limiting. Never fails the writer.
        #[cfg(target_os = "linux")]
        {
            let shown = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                &dir
            };
            match is_tmpfs(&dir) {
                Ok(true) => tracing::warn!(
                    "trace directory {} is on tmpfs: segments are held in RAM and count against memory, not disk. Use a disk-backed directory such as /var/tmp",
                    shown.display()
                ),
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    "could not determine whether trace directory {} is on tmpfs: {e}",
                    shown.display()
                ),
            }
        }
        let stem = SEGMENT_STEM.to_string();
        let fs = Fs::new_disk(&dir, stem.as_str());
        let discovered = fs.discover_existing()?;
        let first_index = discovered.next_active_index;
        let next_index = NonZeroU32::MIN
            .checked_add(first_index)
            .ok_or_else(|| std::io::Error::other("trace segment index overflow"))?;
        let first_path = Self::active_path(&dir, &stem, first_index);
        let handle = fs.create_segment(&first_path)?;
        let state = Self::prepare_segment(BufWriter::new(handle))?;
        let now = time_source().instant().as_std();
        // Adaptation starts short and grows, so the first deadline and the
        // drain that gates it both follow the adapted period, not the ceiling.
        let first_period = adaptive_rotation.map_or(rotation_period, |c| c.min_period);
        let drain_interval = DrainInterval::new(first_period);

        let mut writer = Self {
            dir,
            stem,
            max_file_size,
            max_total_size,
            rotation_period,
            next_rotation_time: Self::next_rotation_from(now, first_period),
            closed_files: discovered.closed_files,
            active_path: first_path,
            state,
            next_index,
            segment_metadata,
            dropped_events: 0,
            seals: Default::default(),
            has_real_events: false,
            metadata_changed_since_seal: false,
            adaptive_rotation,
            current_period: first_period,
            segment_started_at: now,
            prior_seal_kind: SealKind::Drained,
            next_drain_time: drain_interval.next(now),
            fs,
            boot_id: None,
            _namespace_lock: None,
            _mode: PhantomData,
        };
        // Enforce the budget immediately so artifacts from prior writer
        // lifetimes don't push us over the cap before we even rotate once.
        writer.evict_oldest()?;
        Ok(writer)
    }

    /// Set the namespace for this writer:
    /// - `boot_id`: The boot id for the namespace.
    /// - `lock`: The lock file for the namespace. Held until the writer and, with
    ///   `pipeline`, the background worker thread are both gone.
    pub fn set_namespace(&mut self, boot_id: String, lock: std::fs::File) {
        self.boot_id = Some(boot_id);
        self._namespace_lock = Some(Arc::new(lock));
    }

    /// Create a writer that writes to a single file with no rotation or eviction.
    /// The segment is written to `{stem}.0.bin.active` while active, then sealed
    /// to `{stem}.0.bin` on `finalize`. The background worker will symbolize
    /// and gzip it to `{stem}.0.bin.gz`.
    ///
    /// Note: This API does not allow the ability to provide custom segment metadata.
    /// Time-based rotation is disabled.
    pub fn single_file(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        // Unlike rotating writers, `single_file` takes both the directory and
        // the stem from the caller's file path.
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(SEGMENT_STEM)
            .to_string();
        let fs = Fs::new_disk(&dir, stem.as_str());
        let active_path = Self::active_path(&dir, &stem, 0);
        let handle = fs.create_segment(&active_path)?;
        let state = Self::prepare_segment(BufWriter::new(handle))?;
        let now = time_source().instant().as_std();

        Ok(Self {
            dir,
            stem,
            max_file_size: u64::MAX,
            max_total_size: u64::MAX,
            rotation_period: Duration::MAX,
            next_rotation_time: None,
            closed_files: VecDeque::new(),
            active_path,
            state,
            next_index: NonZeroU32::MIN,
            segment_metadata: SegmentMetadata::default(),
            dropped_events: 0,
            seals: Default::default(),
            has_real_events: false,
            metadata_changed_since_seal: false,
            adaptive_rotation: None,
            current_period: Duration::MAX,
            segment_started_at: now,
            prior_seal_kind: SealKind::Drained,
            next_drain_time: DrainInterval::MAX.next(now),
            fs,
            boot_id: None,
            _namespace_lock: None,
            _mode: PhantomData,
        })
    }
}

/// Default segment size when no explicit segment size is provided.
/// Always at least 8 slots of burst headroom in the ring.
fn pick_segment_size(max_total_size: u64) -> u64 {
    const MIN_SLOTS: u64 = 8;
    (max_total_size / MIN_SLOTS).max(1)
}

#[bon::bon]
impl SegmentWriter<Memory> {
    /// Create an in-memory writer with a total byte budget. Segments live in process heap
    /// instead of files. Auto-picks a reasonable segment size,
    /// use [`builder`](Self::builder) for explicit control.
    ///
    /// Same rotation semantics as the disk path. Errors when
    /// `max_total_size == 0`.
    pub fn new(max_total_size: u64) -> std::io::Result<Self> {
        Self::create_in_memory(
            max_total_size,
            pick_segment_size(max_total_size),
            DEFAULT_ROTATION_PERIOD,
            None,
            SegmentMetadata::default(),
        )
    }

    /// Builder for in-memory writer configuration.
    #[builder(builder_type = MemoryBufferBuilder, finish_fn = build)]
    pub fn builder(
        max_total_size: u64,
        /// Override the default segment size.
        max_segment_size: Option<u64>,
        /// Wall-clock rotation period.
        /// `Duration::MAX` or an unrepresentable deadline disables time-based rotation.
        rotation_period: Option<Duration>,
        /// Set the rotation period from the observed byte rate. Off by
        /// default.
        adaptive_rotation: Option<AdaptiveRotationConfig>,
        segment_metadata: Option<Vec<(String, String)>>,
    ) -> std::io::Result<Self> {
        let seg_size = max_segment_size.unwrap_or_else(|| pick_segment_size(max_total_size));
        Self::create_in_memory(
            max_total_size,
            seg_size,
            rotation_period.unwrap_or(DEFAULT_ROTATION_PERIOD),
            adaptive_rotation,
            segment_metadata
                .map(SegmentMetadata::new)
                .unwrap_or_default(),
        )
    }

    fn create_in_memory(
        max_total_size: u64,
        max_segment_size: u64,
        rotation_period: Duration,
        adaptive_rotation: Option<AdaptiveRotationConfig>,
        segment_metadata: SegmentMetadata,
    ) -> std::io::Result<Self> {
        if max_total_size == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "max_total_size must be > 0",
            ));
        }
        if max_segment_size == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "max_segment_size must be > 0",
            ));
        }
        if rotation_period == Duration::from_secs(0) {
            return Err(std::io::Error::other("Rotation period must not be zero"));
        }
        // The active buffer and the worker's in-flight segment live outside the ring, so the ring needs
        // room for at least one sealed segment on top of that reserve.
        let min_total = (crate::fs::PIPELINE_RESERVE_SEGMENTS + 1).saturating_mul(max_segment_size);
        if max_total_size < min_total {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "max_total_size ({max_total_size}) must be >= {min_total} \
                     ({} × max_segment_size: 1 active + 1 in-flight + 1 ring slot)",
                    crate::fs::PIPELINE_RESERVE_SEGMENTS + 1
                ),
            ));
        }
        let fs = Fs::new_in_memory(max_total_size, max_segment_size)?;
        // The memory backend ignores paths, but `active_path` still needs a
        // dir/stem to build its HashMap keys.
        let dir = PathBuf::from("mem");
        let stem = SEGMENT_STEM.to_string();
        let active_path = Self::active_path(&dir, &stem, 0);
        let handle = fs.create_segment(&active_path)?;
        let state = Self::prepare_segment(BufWriter::new(handle))?;
        let now = time_source().instant().as_std();
        // Drain at least as often as we rotate.
        // Adaptation starts short and grows, so the first deadline and the
        // drain that gates it both follow the adapted period, not the ceiling.
        let first_period = adaptive_rotation.map_or(rotation_period, |c| c.min_period);
        let drain_interval = DrainInterval::new(first_period);

        Ok(Self {
            dir,
            stem,
            max_file_size: max_segment_size,
            max_total_size,
            rotation_period,
            next_rotation_time: Self::next_rotation_from(now, first_period),
            closed_files: VecDeque::new(),
            active_path,
            state,
            next_index: NonZeroU32::MIN,
            segment_metadata,
            dropped_events: 0,
            seals: Default::default(),
            has_real_events: false,
            metadata_changed_since_seal: false,
            adaptive_rotation,
            current_period: first_period,
            segment_started_at: now,
            prior_seal_kind: SealKind::Drained,
            next_drain_time: drain_interval.next(now),
            fs,
            boot_id: None,
            _namespace_lock: None,
            _mode: PhantomData,
        })
    }
}

impl<M: BufferMode> SegmentWriter<M> {
    /// Per-process boot identifier, if namespace isolation is active. This is
    /// the name of the [`trace_dir`](Self::trace_dir) subdirectory.
    pub fn boot_id(&self) -> Option<&str> {
        self.boot_id.as_deref()
    }

    /// Directory this writer's trace segments live in. When namespace
    /// isolation is active this is the per-process `{configured_dir}/{boot_id}/`
    /// subdirectory; otherwise it is the configured directory directly. Use
    /// this to locate the segment files on disk.
    pub fn trace_dir(&self) -> &Path {
        &self.dir
    }

    /// Segment filename stem, e.g. `trace` for `trace.0.bin`.
    pub fn trace_stem(&self) -> &str {
        &self.stem
    }

    /// The path of the currently active (being-written) segment file.
    pub fn current_active_path(&self) -> &Path {
        &self.active_path
    }

    /// Create an encoder, write the file header, segment metadata, and a
    /// clock-sync anchor, then convert to a [`RawEncoder`] for the
    /// remainder of the file's lifetime.
    fn prepare_segment(writer: BufWriter<ActiveHandle>) -> std::io::Result<WriterState> {
        let mut encoder = Encoder::new_to(writer)?;
        let (mono, real) = clock_pair();
        encoder.write(&ClockSyncEvent {
            timestamp_ns: mono,
            realtime_ns: real,
        })?;
        Ok(WriterState::Active {
            writer: encoder.into_raw_encoder(),
            need_metadata: true,
        })
    }

    fn write_metadata_if_needed(&mut self) -> std::io::Result<()> {
        match &mut self.state {
            WriterState::Active {
                writer,
                need_metadata,
            } => {
                if *need_metadata {
                    Self::write_segment_metadata(writer, &self.segment_metadata.entries)?;
                }
                *need_metadata = false;
                Ok(())
            }
            WriterState::Finished => Ok(()),
        }
    }

    /// Record whether this segment holds its own time window.
    ///
    /// Repeats the full entry map, so readers that replace their metadata on
    /// each `SegmentMetadataEvent` keep the entries written at segment start.
    /// A failed write is logged and the segment is sealed without the key.
    fn write_seal_metadata(&mut self, kind: SealKind) {
        let complete = kind.is_clean() && self.prior_seal_kind.is_clean();
        let mut entries = self.segment_metadata.entries.clone();
        entries.push((SEGMENT_COMPLETE_KEY.to_string(), complete.to_string()));
        let WriterState::Active { writer, .. } = &mut self.state else {
            return;
        };
        if let Err(e) = Self::write_segment_metadata(writer, &entries) {
            rate_limited!(Duration::from_secs(60), {
                tracing::warn!("failed to write seal metadata: {e}");
            });
        }
    }

    /// Write a `SegmentMetadataEvent` and a fresh `ClockSyncEvent` into
    /// the current active segment.
    fn write_segment_metadata(
        writer: &mut RawEncoder<BufWriter<ActiveHandle>>,
        entries: &[(String, String)],
    ) -> std::io::Result<()> {
        let mut enc = Encoder::new();
        let entries = entries.to_vec();
        let (mono, real) = clock_pair();
        enc.write(&SegmentMetadataEvent {
            timestamp_ns: mono,
            entries,
        })?;
        enc.write(&ClockSyncEvent {
            timestamp_ns: mono,
            realtime_ns: real,
        })?;
        writer.write_raw(&enc.finish())?;
        Ok(())
    }

    /// Path for a segment that is actively being written.
    fn active_path(dir: &Path, stem: &str, index: u32) -> PathBuf {
        dir.join(format!("{stem}.{index}.bin.active"))
    }

    fn current_index(&self) -> u32 {
        // NonZeroU32 guarantees this subtraction never saturates.
        self.next_index.get().saturating_sub(1)
    }

    /// Compute the next rotation deadline as `now + period`, or `None` when
    /// `period == Duration::MAX` or the deadline is unrepresentable
    /// (time-based rotation disabled).
    fn next_rotation_from(now: Instant, period: Duration) -> Option<Instant> {
        if period == Duration::MAX {
            None
        } else {
            now.checked_add(period)
        }
    }

    fn rotate(&mut self, kind: SealKind) -> std::io::Result<()> {
        if matches!(self.state, WriterState::Finished) {
            return Ok(());
        }
        // Stamp before advancing: write_seal_metadata reports the previous
        // segment's seal, so it has to run before `prior_seal_kind` moves on.
        self.write_seal_metadata(kind);
        self.prior_seal_kind = kind;
        self.count_seal(kind);

        // Advance timers up front. If anything below fails the flush loop must
        // NOT see should_drain() return true on the next 5ms tick — otherwise
        // it busy-spins re-attempting the same failing rotate.
        let now = time_source().instant().as_std();
        let filled = self.active_bytes();
        self.adapt_rotation_period(
            filled,
            now.saturating_duration_since(self.segment_started_at),
        );
        self.segment_started_at = now;
        self.next_rotation_time = Self::next_rotation_from(now, self.current_period);
        self.next_drain_time = self.drain_interval().next(now);

        // Take ownership of the encoder (state is Finished until new segment opens).
        let WriterState::Active {
            writer: mut raw, ..
        } = std::mem::replace(&mut self.state, WriterState::Finished)
        else {
            return Ok(());
        };

        // Best-effort flush. If the underlying file is gone the buffered bytes
        // are already lost; proceed to rotate rather than erroring.
        let _ = raw.flush();
        let closed_size = raw.bytes_written();
        let current_index = self.current_index();

        // Extract the ActiveHandle for sealing.
        let bw: BufWriter<ActiveHandle> = raw.into_inner();
        let handle: ActiveHandle = bw
            .into_inner()
            .unwrap_or_else(|e| e.into_inner().into_parts().0);

        // Seal the current segment. If `.active` was removed externally
        // (disk only: operator, log rotation, container teardown) abandon the
        // segment and start a fresh one.
        match self.fs.seal(handle, &self.active_path, current_index) {
            Ok(seg_ref) => {
                if M::IS_DISK {
                    self.closed_files.push_back((seg_ref, closed_size));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!(
                        "active trace file {} disappeared before sealing; \
                         abandoning segment and starting a fresh one",
                        self.active_path.display()
                    );
                });
            }
            Err(e) => {
                // state is already Finished from mem::replace above
                return Err(e);
            }
        }

        let new_index = self.next_index.get();
        let Some(next_index) = self.next_index.checked_add(1) else {
            // The final sealed segment still counts toward the retention budget.
            self.evict_oldest()?;
            return Err(std::io::Error::other("trace segment index overflow"));
        };
        self.next_index = next_index;
        let new_path = Self::active_path(&self.dir, &self.stem, new_index);

        // Open the new active segment. The backend self-heals if a disk
        // parent directory was removed underneath us, any other failure
        // leaves state = Finished so the writer stops cleanly rather than
        // retrying every drain cycle.
        let handle: ActiveHandle = self.fs.create_segment(&new_path)?;

        self.state = match Self::prepare_segment(BufWriter::new(handle)) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.fs.remove_active(&new_path);
                return Err(e);
            }
        };
        self.active_path = new_path;
        self.has_real_events = false;
        self.metadata_changed_since_seal = false;

        tracing::debug!(segment_index = new_index, "rotated to new trace segment");
        self.evict_oldest()?;
        Ok(())
    }

    fn active_bytes(&self) -> u64 {
        match &self.state {
            WriterState::Active { writer, .. } => writer.bytes_written(),
            WriterState::Finished => 0,
        }
    }

    /// What the period estimate aims each segment at, kept under
    /// `max_file_size` so an estimate that runs a little long still rotates on
    /// the clock.
    fn target_segment_bytes(&self) -> u64 {
        if let Some(bytes) = self.adaptive_rotation.and_then(|c| c.target_bytes) {
            return bytes;
        }
        // Divide first: max_file_size is u64::MAX when rotation is disabled.
        // The percentage is bounded at compile time, so multiplication cannot saturate.
        (self.max_file_size / 100).saturating_mul(ROTATION_TARGET_PERCENT)
    }

    /// How often thread-local buffers are drained.
    fn drain_interval(&self) -> DrainInterval {
        DrainInterval::new(self.current_period)
    }

    /// Re-estimate the rotation period from the byte rate of the segment just
    /// closed, so the next one reaches the byte target as the period expires.
    ///
    /// The new period is capped at [`ROTATION_GROWTH_FACTOR`] times the current
    /// one, so reaching a much longer period takes several rotations. A shorter
    /// period applies immediately.
    fn adapt_rotation_period(&mut self, closed_bytes: u64, elapsed: Duration) {
        let Some(config) = self.adaptive_rotation else {
            return;
        };
        let secs = elapsed.as_secs_f64();
        if closed_bytes == 0 || secs <= 0.0 {
            return;
        }
        let rate = closed_bytes as f64 / secs;
        let Ok(estimate) = Duration::try_from_secs_f64(self.target_segment_bytes() as f64 / rate)
        else {
            return;
        };
        let ceiling = config.max_period.unwrap_or(self.rotation_period);
        let floor = config.min_period.min(ceiling);
        let capped = estimate.min(self.current_period.saturating_mul(ROTATION_GROWTH_FACTOR));
        self.current_period = capped.clamp(floor, ceiling);
    }

    /// Total size across all closed + active segments (disk mode only).
    /// Always returns 0 in memory mode, eviction is handled by the memory backend.
    fn total_size(&self) -> u128 {
        if !M::IS_DISK {
            return 0;
        }
        // Widen so even a u64::MAX budget can detect and evict an overshoot.
        self.closed_files
            .iter()
            .fold(u128::from(self.active_bytes()), |total, (_, size)| {
                total.saturating_add(u128::from(*size))
            })
    }

    fn evict_oldest(&mut self) -> std::io::Result<()> {
        if !M::IS_DISK {
            return Ok(());
        }
        // Always keep at least the current file.
        while self.total_size() > u128::from(self.max_total_size) && !self.closed_files.is_empty() {
            if let Some((seg_ref, _size)) = self.closed_files.pop_front() {
                self.fs.remove_sealed(&seg_ref, RemoveReason::Eviction);
            }
        }
        // If even the current file alone exceeds total budget, stop writing.
        if self.total_size() > u128::from(self.max_total_size) {
            self.state = WriterState::Finished;
        }
        Ok(())
    }

    /// Rotate if the current file exceeds max_file_size.
    /// Called after writing a complete logical unit (def + event).
    fn maybe_rotate(&mut self) -> std::io::Result<()> {
        let WriterState::Active { writer: raw, .. } = &self.state else {
            return Ok(());
        };
        if raw.bytes_written() > self.max_file_size {
            self.rotate(SealKind::Overflow)?;
        }
        Ok(())
    }
}

impl<M: BufferMode> SegmentWriter<M> {
    /// The filesystem backend, handed to the worker so it can drain sealed
    /// segments. Only needed when the pipeline worker is compiled in.
    #[cfg(feature = "pipeline")]
    pub(crate) fn fs_handle(&self) -> Option<Arc<Fs>> {
        Some(Arc::clone(&self.fs))
    }

    /// The namespace lock, handed to the worker so a peer's startup GC leaves
    /// the segments it has yet to drain alone.
    #[cfg(feature = "pipeline")]
    pub(crate) fn namespace_lock(&self) -> Option<Arc<std::fs::File>> {
        self._namespace_lock.clone()
    }

    /// Flush buffered data to the underlying storage.
    pub fn flush(&mut self) -> std::io::Result<()> {
        if let WriterState::Active { writer: raw, .. } = &mut self.state {
            raw.flush()?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn segment_metadata(&self) -> &[(String, String)] {
        &self.segment_metadata.entries
    }

    /// Merge the segment metadata entries written into the next rotated segment.
    ///
    /// Accepts any iterator so callers can drain a reused buffer (retaining its
    /// capacity) instead of handing over an owned `Vec`. A `Vec` still works.
    pub fn update_segment_metadata(&mut self, entries: impl IntoIterator<Item = (String, String)>) {
        if self.segment_metadata.merge(entries.into_iter()) {
            match &mut self.state {
                WriterState::Active { need_metadata, .. } => *need_metadata = true,
                WriterState::Finished => {}
            }
            self.metadata_changed_since_seal = true;
        }
    }

    pub(crate) fn write_current_segment_metadata(&mut self) -> std::io::Result<()> {
        self.write_metadata_if_needed()
    }

    fn count_seal(&mut self, kind: SealKind) {
        let counter = if kind.is_clean() {
            &mut self.seals.segments_sealed_clean
        } else {
            &mut self.seals.segments_sealed_undrained
        };
        *counter = counter.saturating_add(1);
    }

    pub(crate) fn seal_counts(&self) -> crate::metrics::SealCounts {
        self.seals
    }

    pub(crate) fn should_drain(&self) -> bool {
        matches!(self.state, WriterState::Active { .. })
            && self.has_real_events
            && time_source().instant().as_std() >= self.next_drain_time
    }

    pub(crate) fn drained(&mut self) -> std::io::Result<bool> {
        if matches!(self.state, WriterState::Finished) || !self.has_real_events {
            return Ok(false);
        }
        let now = time_source().instant().as_std();
        if self
            .next_rotation_time
            .is_some_and(|deadline| now >= deadline)
        {
            self.rotate(SealKind::Drained)?;
            return Ok(true);
        }
        // Periodic drain without rotation; advance the drain timer.
        self.next_drain_time = self.drain_interval().next(now);
        Ok(false)
    }

    /// Finalize the writer: flush, seal the active segment, and prevent further
    /// writes. Terminal — the writer is inert afterward.
    pub fn finalize(&mut self) -> std::io::Result<()> {
        if matches!(self.state, WriterState::Finished) {
            rate_limited!(Duration::from_secs(60), {
                tracing::warn!("writer is already closed.");
            });
            self.fs.mark_writer_done();
            return Ok(());
        }
        self.write_seal_metadata(SealKind::Drained);
        self.count_seal(SealKind::Drained);
        // Best-effort flush: if the file is gone the bytes are already lost.
        let _ = self.flush();

        // Take ownership of the encoder (state -> Finished).
        let WriterState::Active { writer: raw, .. } =
            std::mem::replace(&mut self.state, WriterState::Finished)
        else {
            self.fs.mark_writer_done();
            return Ok(());
        };

        let bytes_written = raw.bytes_written();
        let bw: BufWriter<ActiveHandle> = raw.into_inner();
        let handle: ActiveHandle = bw
            .into_inner()
            .unwrap_or_else(|e| e.into_inner().into_parts().0);

        let current_index = self.current_index();

        if self.has_real_events || (self.metadata_changed_since_seal && self.next_index.get() > 1) {
            match self.fs.seal(handle, &self.active_path, current_index) {
                Ok(seg_ref) => {
                    if M::IS_DISK {
                        self.closed_files.push_back((seg_ref, bytes_written));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    rate_limited!(Duration::from_secs(60), {
                        tracing::warn!(
                            "active trace file {} disappeared before finalize; \
                             dropping segment",
                            self.active_path.display()
                        );
                    });
                }
                Err(e) => {
                    self.fs.mark_writer_done();
                    return Err(e);
                }
            }
        } else {
            // No events or changed metadata for a preceding segment. Remove
            // instead of uploading an unchanged empty segment.
            tracing::debug!(
                "removing empty final segment {}",
                self.active_path.display()
            );
            if let Err(e) = self.fs.remove_active(&self.active_path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                self.fs.mark_writer_done();
                return Err(e);
            }
        }

        // Final sealed segment must count toward the eviction budget too,
        // otherwise finalize can leave the directory over `max_total_size`.
        // No-ops on memory mode (`!M::IS_DISK`).
        if let Err(e) = self.evict_oldest() {
            self.fs.mark_writer_done();
            return Err(e);
        }
        self.fs.mark_writer_done();
        Ok(())
    }

    // `pub(crate)` in production: the flush loop drives it. `pub` under
    // `test-util` so sibling-crate tests/benches can write pre-encoded batches.
    crate::test_util_pub! {
    /// Transcode an encoded batch into the active segment.
    fn write_encoded_batch(&mut self, batch: &Batch) -> std::io::Result<()> {
        self.write_metadata_if_needed()?;
        let WriterState::Active { writer: raw, .. } = &mut self.state else {
            self.dropped_events = self.dropped_events.saturating_add(batch.event_count());
            return Ok(());
        };
        if batch.event_count() > 0 {
            // Note: we do NOT advance next_rotation_time or next_drain_time
            // when the first event arrives in an empty segment, even if the
            // timers are stale. The drain state machine (Idle → EpochBumped →
            // drain) takes 3 flush cycles (~15ms) to complete, so by the time
            // drained() is called there will be multiple batches in the segment,
            // not a single event. Advancing the timers here would skip rotation
            // windows and produce fewer segments than expected.
            // Raw-copy the thread-local batch. Each batch is self-contained
            // (starts with its own header), so the next batch's header acts as
            // the reset frame for decoders.
            raw.write_raw(batch.encoded_bytes())?;
            self.has_real_events = true;
            self.maybe_rotate()?;
        }
        Ok(())
    }
    }
}

impl<M: BufferMode> Drop for SegmentWriter<M> {
    fn drop(&mut self) {
        if self.dropped_events > 0 {
            rate_limited!(Duration::from_secs(60), {
                tracing::info!(
                    target: "dial9_telemetry",
                    dropped_events = self.dropped_events,
                    "SegmentWriter dropped events after finalization"
                );
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dial9_trace_format::TraceEvent;
    use std::collections::HashMap;
    use std::io::Read;
    use tempfile::TempDir;

    /// A minimal data event for exercising the writer, distinct from the bus's
    /// own framing events (`ClockSyncEvent`/`SegmentMetadataEvent`) so the
    /// decode helper can tell real events from the per-segment framing.
    #[derive(TraceEvent)]
    #[traceevent(wire_slot)]
    struct TestEvent {
        #[traceevent(timestamp)]
        timestamp_ns: u64,
        value: u64,
    }

    /// Decoded view of a trace, classified by frame name via the registry.
    #[derive(Debug)]
    enum Decoded {
        ClockSync {
            timestamp_ns: u64,
            realtime_ns: u64,
        },
        SegmentMetadata {
            timestamp_ns: u64,
            entries: HashMap<String, String>,
        },
        Data {
            timestamp_ns: u64,
        },
    }

    fn decode_all(data: &[u8]) -> Vec<Decoded> {
        use dial9_trace_format::decoder::{DecodedFrameRef, Decoder};
        use dial9_trace_format::types::FieldValueRef;

        let mut dec = Decoder::new(data).expect("valid trace header");
        let mut out = Vec::new();
        while let Some(frame) = dec.next_frame_ref().expect("decode frame") {
            let DecodedFrameRef::Event {
                type_id,
                timestamp_ns,
                values,
            } = frame
            else {
                continue;
            };
            let ts = timestamp_ns;
            let name = dec.registry().get(type_id).map(|s| s.name());
            match name {
                Some("ClockSyncEvent") => {
                    let realtime_ns = match values.first() {
                        Some(FieldValueRef::Varint(v)) => *v,
                        other => panic!("ClockSyncEvent realtime_ns: {other:?}"),
                    };
                    out.push(Decoded::ClockSync {
                        timestamp_ns: ts,
                        realtime_ns,
                    });
                }
                Some("SegmentMetadataEvent") => {
                    let entries = match values.first() {
                        Some(FieldValueRef::StringMap(m)) => m
                            .iter()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect(),
                        other => panic!("SegmentMetadataEvent entries: {other:?}"),
                    };
                    out.push(Decoded::SegmentMetadata {
                        timestamp_ns: ts,
                        entries,
                    });
                }
                _ => out.push(Decoded::Data { timestamp_ns: ts }),
            }
        }
        out
    }

    /// Encode a single event into a self-contained batch (header + event),
    /// matching the format produced by ThreadLocalBuffer.
    fn test_batch() -> Batch {
        let mut enc = Encoder::new_to(Vec::new()).unwrap();
        enc.write(&TestEvent {
            timestamp_ns: 1000,
            value: 0,
        })
        .unwrap();
        Batch::new(enc.into_inner(), 1)
    }

    fn rotating_file(base: &std::path::Path, i: u32) -> String {
        format!("{}.{}.bin", base.display(), i)
    }

    /// Read all data (non-framing) events from a trace file.
    fn read_trace_events(path: &str) -> Vec<Decoded> {
        let data = std::fs::read(path).unwrap();
        decode_all(&data)
            .into_iter()
            .filter(|e| matches!(e, Decoded::Data { .. }))
            .collect()
    }

    /// Total size of all trace files (.bin and .active) in a directory.
    fn total_disk_usage(dir: &std::path::Path) -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let p = e.path();
                p.extension()
                    .is_some_and(|ext| ext == "bin" || ext == "active")
            })
            .map(|e| e.metadata().unwrap().len())
            .sum()
    }

    /// Write one batch to a temp file and return the file size.
    /// This captures the actual overhead (header + schema + event) so tests
    /// don't depend on hardcoded format sizes.
    fn single_event_file_size() -> u64 {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("probe.bin");
        let mut w = DiskBuffer::single_file(&path).unwrap();
        w.write_encoded_batch(&test_batch()).unwrap();
        w.flush().unwrap();
        std::fs::metadata(w.current_active_path()).unwrap().len()
    }

    #[test]
    fn test_writer_creation() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test_trace_v2.bin");
        let writer = DiskBuffer::single_file(&path);
        assert!(writer.is_ok());
    }

    #[test]
    fn test_drain_interval_caps_deadlines_at_30_seconds() {
        let now = Instant::now();
        for (period, expected) in [
            (Duration::ZERO, Duration::ZERO),
            (Duration::from_secs(5), Duration::from_secs(5)),
            (Duration::from_secs(30), Duration::from_secs(30)),
            (Duration::from_secs(31), Duration::from_secs(30)),
            (Duration::MAX, Duration::from_secs(30)),
        ] {
            let deadline = DrainInterval::new(period).next(now);
            assert_eq!(deadline.duration_since(now), expected);
        }
    }

    #[test]
    fn derive_max_file_size_caps_large_budgets_at_100_mib() {
        assert_eq!(
            derive_max_file_size(1024 * BYTES_PER_MIB),
            100 * BYTES_PER_MIB
        );
    }

    #[test]
    fn derive_max_file_size_uses_quarter_of_small_budgets() {
        assert_eq!(derive_max_file_size(64 * BYTES_PER_MIB), 16 * BYTES_PER_MIB);
    }

    #[test]
    fn builder_defaults_max_file_size_from_total_size() {
        let dir = TempDir::new().unwrap();
        let total = 64 * BYTES_PER_MIB;
        let writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_total_size(total)
            .build()
            .expect("builder should succeed without max_file_size");
        assert_eq!(writer.max_file_size, derive_max_file_size(total));
    }

    #[test]
    fn builder_honors_explicit_max_file_size() {
        let dir = TempDir::new().unwrap();
        let writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(7 * BYTES_PER_MIB)
            .max_total_size(64 * BYTES_PER_MIB)
            .build()
            .expect("builder should succeed");
        assert_eq!(writer.max_file_size, 7 * BYTES_PER_MIB);
    }

    #[test]
    fn test_write_event() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test_event_v2.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();

        let metadata = std::fs::metadata(writer.current_active_path()).unwrap();
        assert!(
            metadata.len() > 0,
            "file should not be empty after writing an event"
        );
    }

    #[test]
    fn test_write_batch_sizes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test_batch_v2.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();

        let one_event_size = single_event_file_size();

        for _ in 0..2 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.flush().unwrap();

        let metadata = std::fs::metadata(writer.current_active_path()).unwrap();
        // Two events should be larger than one event
        assert!(metadata.len() > one_event_size);
    }

    #[test]
    fn test_binary_format_header() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test_format_v2.bin");
        let writer = DiskBuffer::single_file(&path).unwrap();
        let active = writer.current_active_path().to_owned();
        drop(writer);

        let mut file = std::fs::File::open(&active).unwrap();
        let mut magic = [0u8; 4];
        file.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, b"TRC\0");
    }

    #[test]
    fn test_rotating_writer_creation() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(4096)
            .build()
            .unwrap();
        writer.finalize().unwrap();

        // No real events were written, so finalize removes the empty segment.
        assert!(
            !dir.path().join("trace.0.bin").exists(),
            "empty segment should not be sealed"
        );
        assert!(
            !dir.path().join("trace.0.bin.active").exists(),
            "active file should be removed"
        );
    }

    #[test]
    fn test_rotating_writer_rotation() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        // Set max_file_size to fit ~1 event so rotation triggers quickly
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..3 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // All 3 events should be readable across rotated files
        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 3);
    }

    #[test]
    fn test_rotation_stops_on_segment_index_overflow() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let retained_index = u32::MAX.checked_sub(2).unwrap();
        std::fs::write(rotating_file(&base, retained_index), []).unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(u64::MAX)
            .build()
            .unwrap();
        assert_eq!(writer.next_index.get(), u32::MAX);
        writer.write_encoded_batch(&test_batch()).unwrap();

        let err = writer.rotate(SealKind::Drained).unwrap_err();

        assert_eq!(err.to_string(), "trace segment index overflow");
        assert!(matches!(writer.state, WriterState::Finished));
        assert_eq!(writer.next_index.get(), u32::MAX);
        let sealed_index = u32::MAX.checked_sub(1).unwrap();
        assert_eq!(
            read_trace_events(&rotating_file(&base, sealed_index)).len(),
            1
        );
        assert!(!DiskBuffer::active_path(dir.path(), SEGMENT_STEM, u32::MAX).exists());
        assert!(!DiskBuffer::active_path(dir.path(), SEGMENT_STEM, 0).exists());
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.finalize().unwrap();
    }

    #[test]
    fn test_rotation_index_overflow_evicts_to_budget() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let retained_index = u32::MAX.checked_sub(2).unwrap();
        let retained = rotating_file(&base, retained_index);
        std::fs::write(&retained, vec![0u8; 9_000]).unwrap();
        let budget = 10_000;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(budget)
            .build()
            .unwrap();
        assert!(Path::new(&retained).exists());
        while writer.total_size() <= u128::from(budget) {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        assert!(writer.active_bytes() < budget);

        assert_eq!(
            writer.rotate(SealKind::Drained).unwrap_err().to_string(),
            "trace segment index overflow"
        );
        assert!(
            total_disk_usage(dir.path()) <= budget,
            "index exhaustion must enforce the retention budget"
        );
        assert!(!Path::new(&retained).exists());
        let sealed_index = u32::MAX.checked_sub(1).unwrap();
        assert!(!read_trace_events(&rotating_file(&base, sealed_index)).is_empty());

        writer.finalize().unwrap();
        assert!(total_disk_usage(dir.path()) <= budget);
    }

    #[tokio::test(start_paused = true)]
    async fn test_timed_rotation_index_overflow_stops_drains() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));
        let dir = TempDir::new().unwrap();
        let retained_index = u32::MAX.checked_sub(2).unwrap();
        std::fs::write(dir.path().join(format!("trace.{retained_index}.bin")), []).unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();

        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(writer.should_drain());
        assert_eq!(
            writer.drained().unwrap_err().to_string(),
            "trace segment index overflow"
        );
        assert!(!writer.should_drain());

        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            !writer.should_drain(),
            "a finished writer must not request drains after its deadlines expire"
        );
        assert!(
            !writer.drained().unwrap(),
            "a finished writer must not report a rotation"
        );
    }

    #[test]
    fn test_restart_rejects_exhausted_segment_indices_before_creating_active_file() {
        let dir = TempDir::new().unwrap();
        let last_index = u32::MAX.checked_sub(1).unwrap();
        let retained = dir.path().join(format!("trace.{last_index}.bin"));
        std::fs::write(&retained, []).unwrap();

        let err = DiskBuffer::builder()
            .base_path(dir.path())
            .max_total_size(u64::MAX)
            .build()
            .unwrap_err();

        assert_eq!(err.to_string(), "trace segment index overflow");
        assert!(retained.exists());
        assert!(!DiskBuffer::active_path(dir.path(), SEGMENT_STEM, u32::MAX).exists());
    }

    #[test]
    fn test_rotating_writer_eviction() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        let max_file_size = one_event;
        let max_total_size = max_file_size * 3;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(max_file_size)
            .max_total_size(max_total_size)
            .build()
            .unwrap();

        for _ in 0..10 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // Key invariant: total disk usage stays within budget
        assert!(total_disk_usage(dir.path()) <= max_total_size);

        // Oldest files should be evicted
        assert!(!std::path::Path::new(&rotating_file(&base, 0)).exists());
    }

    #[test]
    fn test_eviction_handles_total_size_above_u64_max() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(u64::MAX)
            .build()
            .unwrap();
        for (index, size) in [(10, u64::MAX), (11, 1)] {
            let path = dir.path().join(format!("trace.{index}.bin"));
            std::fs::write(&path, []).unwrap();
            writer.closed_files.push_back((
                SegmentRef::Disk(crate::sealed::SealedSegment { path, index }),
                size,
            ));
        }
        assert!(writer.total_size() > u128::from(u64::MAX));

        writer.evict_oldest().unwrap();

        assert!(!dir.path().join("trace.10.bin").exists());
        assert!(dir.path().join("trace.11.bin").exists());
        assert_eq!(writer.closed_files.len(), 1);
        assert!(writer.total_size() <= u128::from(writer.max_total_size));
        assert!(matches!(writer.state, WriterState::Active { .. }));
    }

    #[test]
    fn test_rotating_writer_stops_when_over_budget() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        // Small file size to force rotation, total budget fits ~1 file
        let max_file_size = one_event;
        let max_total_size = one_event + 5;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(max_file_size)
            .max_total_size(max_total_size)
            .build()
            .unwrap();

        for _ in 0..100 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // Should have stopped writing — total events across all files < 100
        let total: usize = (0..100)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert!(
            total < 100,
            "should have stopped writing, got {total} events"
        );
    }

    /// Bug: write_encoded_batch sets stopped=true when total_size slightly exceeds
    /// max_total_size, without attempting eviction. This happens right after
    /// rotate() + evict_oldest() brings total_size just under budget, then the
    /// first batch in the new file pushes it a few bytes over. The writer
    /// permanently stops even though eviction could free space.
    ///
    /// Reproduces the stress test failure: 64-worker runtime with 1MB segments
    /// and 100MB budget stops producing segments after ~100 rotations.
    #[test]
    fn test_writer_stops_on_tiny_overshoot_after_eviction() {
        let dir = TempDir::new().unwrap();
        // Use max_file_size that doesn't evenly divide by batch size,
        // so files end up slightly under max_file_size (with leftover bytes).
        // Over 100 files, these leftovers accumulate and push total_size
        // past max_total_size after eviction.
        let max_file_size = 200;
        let num_files = 100u64;
        let max_total_size = max_file_size * num_files;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(max_file_size)
            .max_total_size(max_total_size)
            .build()
            .unwrap();

        // Write many batches. The batch size doesn't divide evenly into
        // (max_file_size - header), so each file wastes a few bytes. After
        // 100 rotations, total_size drifts above max_total_size.
        for i in 0..5000 {
            writer.write_encoded_batch(&test_batch()).unwrap();
            if matches!(writer.state, WriterState::Finished) {
                panic!(
                    "Writer stopped at batch {i}! total_size={}, max_total_size={}, \
                     closed_files={}. \
                     write_encoded_batch should try eviction before stopping.",
                    writer.total_size(),
                    max_total_size,
                    writer.closed_files.len()
                );
            }
        }
    }

    #[test]
    fn test_rotating_writer_file_naming() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..5 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // Should have created multiple files with sequential naming
        assert!(
            std::path::Path::new(&rotating_file(&base, 0)).exists(),
            "File 0 should exist"
        );
        // All events should be readable
        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 5);
    }

    #[test]
    fn test_write_batch_across_rotation_boundary() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..3 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // All 3 events should be readable across the rotated files.
        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 3);
    }

    #[test]
    fn test_rotated_files_have_valid_headers() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..3 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // Each rotated file must be a self-contained, readable trace.
        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len() // panics if corrupt
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 3);
    }

    #[test]
    fn test_flush_after_stop() {
        let dir = TempDir::new().unwrap();
        // Total budget smaller than one file — stops immediately
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(10_000)
            .max_total_size(50)
            .build()
            .unwrap();

        for _ in 0..5 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        // Repeated flush after stop should not error
        assert!(writer.flush().is_ok());
        assert!(writer.flush().is_ok());
    }

    #[test]
    fn test_mixed_event_sizes() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..3 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // All events should be readable across files.
        let mut total = 0;
        for i in 0..10 {
            let f = rotating_file(&base, i);
            if std::path::Path::new(&f).exists() {
                total += read_trace_events(&f).len();
            }
        }
        assert_eq!(total, 3);
    }

    #[test]
    fn test_event_exactly_on_max_file_size_boundary() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        // Exactly fits one event file — second event triggers rotation
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..2 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // Both events readable across files
        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 2);
    }

    #[test]
    fn test_active_suffix_while_writing() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(100000)
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();

        // Current file should have .active suffix
        let active = dir.path().join("trace.0.bin.active");
        assert!(active.exists(), "active file should exist while writing");
        let sealed = dir.path().join("trace.0.bin");
        assert!(!sealed.exists(), "sealed file should not exist yet");
    }

    #[test]
    fn test_rotation_seals_previous_file() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        // Write 2 events — triggers rotation after first
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();

        // First file should be sealed (.bin), second should be active
        assert!(
            dir.path().join("trace.0.bin").exists(),
            "rotated file should be sealed"
        );
        assert!(
            !dir.path().join("trace.0.bin.active").exists(),
            "rotated file should not be active"
        );
        assert!(
            dir.path().join("trace.1.bin.active").exists(),
            "current file should be active"
        );
        assert!(
            !dir.path().join("trace.1.bin").exists(),
            "current file should not be sealed"
        );
    }

    #[test]
    fn test_finalize_renames_current_file() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(100000)
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.finalize().unwrap();

        assert!(
            dir.path().join("trace.0.bin").exists(),
            "file should be sealed after finalize()"
        );
        assert!(
            !dir.path().join("trace.0.bin.active").exists(),
            "active file should be gone after finalize()"
        );
    }

    #[test]
    fn test_finalize_preserves_metadata_updated_after_rotation() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1)
            .max_total_size(100_000)
            .segment_metadata(vec![("runtime.svc".into(), "0".into())])
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.update_segment_metadata(vec![("runtime.svc".into(), "1".into())]);
        writer.finalize().unwrap();

        let path = dir.path().join("trace.1.bin");
        let bytes = std::fs::read(&path).expect("changed final metadata must be sealed");
        let metadata = decode_all(&bytes)
            .into_iter()
            .filter_map(|event| match event {
                Decoded::SegmentMetadata { entries, .. } => Some(entries),
                _ => None,
            })
            .next_back()
            .expect("final segment metadata");
        assert_eq!(metadata.get("runtime.svc").map(String::as_str), Some("1"));
    }

    #[test]
    fn test_finalize_removes_initial_metadata_only_segment() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(100_000)
            .build()
            .unwrap();
        writer.update_segment_metadata(vec![("runtime.svc".into(), "0".into())]);
        writer.finalize().unwrap();

        assert!(!dir.path().join("trace.0.bin").exists());
        assert!(!dir.path().join("trace.0.bin.active").exists());
    }

    #[test]
    fn test_finalize_removes_empty_segment_after_rotation() {
        let dir = TempDir::new().unwrap();
        // Small max_file_size so one event triggers rotation.
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1)
            .max_total_size(100_000)
            .segment_metadata(vec![("runtime.svc".into(), "0".into())])
            .build()
            .unwrap();
        // Write an event — this fills segment 0 and triggers rotation to segment 1.
        writer.write_encoded_batch(&test_batch()).unwrap();
        // Segment 0 is sealed, segment 1 is active with only header + metadata.
        assert!(dir.path().join("trace.0.bin").exists());
        assert!(dir.path().join("trace.1.bin.active").exists());
        writer.update_segment_metadata(vec![("runtime.svc".into(), "0".into())]);

        // Finalize should remove the empty segment 1 instead of sealing it.
        writer.finalize().unwrap();
        assert!(
            !dir.path().join("trace.1.bin").exists(),
            "empty segment should not be sealed"
        );
        assert!(
            !dir.path().join("trace.1.bin.active").exists(),
            "empty active file should be removed"
        );
        // Segment 0 should still exist.
        assert!(dir.path().join("trace.0.bin").exists());
    }

    #[test]
    fn test_single_file_no_active_suffix() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        // single_file seals to test.0.bin after finalize, no leftover .active
        assert!(dir.path().join("test.0.bin").exists());
        assert!(!dir.path().join("test.0.bin.active").exists());
    }

    #[test]
    #[cfg(feature = "pipeline")]
    fn test_single_file_sealed_segment_discoverable_by_worker() {
        use crate::sealed::find_sealed_segments;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trace.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let segments = find_sealed_segments(dir.path(), "trace").unwrap();
        assert_eq!(
            segments.len(),
            1,
            "worker should find exactly one sealed segment"
        );
        assert_eq!(segments[0].path, dir.path().join("trace.0.bin"));
    }

    #[test]
    fn test_segment_metadata_roundtrip() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .segment_metadata(vec![
                ("service".into(), "checkout-api".into()),
                ("host".into(), "i-0abc123".into()),
            ])
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let all_events = decode_all(&std::fs::read(format!("{}.0.bin", base.display())).unwrap());
        let metadata: Vec<_> = all_events
            .iter()
            .filter_map(|e| match e {
                Decoded::SegmentMetadata { entries, .. } => Some(entries.clone()),
                _ => None,
            })
            .collect();
        // One written when the segment opened, one when it was sealed.
        assert_eq!(metadata.len(), 2);
        assert!(
            metadata[0].get("service").map(String::as_str) == Some("checkout-api"),
            "missing service entry: {:?}",
            metadata[0]
        );
        assert!(
            metadata[0].get("host").map(String::as_str) == Some("i-0abc123"),
            "missing host entry: {:?}",
            metadata[0]
        );
        assert_eq!(
            metadata[0].get(DIAL9_VERSION_KEY).map(String::as_str),
            Some(DIAL9_VERSION_VALUE),
            "missing built-in dial9.dial9-tokio-telemetry.version: {:?}",
            metadata[0]
        );
    }

    #[test]
    fn test_segment_metadata_written_in_every_rotated_file() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .segment_metadata(vec![("k".into(), "v".into())])
            .build()
            .unwrap();

        for _ in 0..5 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "bin"))
            .collect();
        files.sort();
        assert!(files.len() >= 2, "expected at least 2 files from rotation");

        for file in &files {
            let all_events = decode_all(&std::fs::read(file).unwrap());
            let has_metadata = all_events.iter().any(|e| match e {
                Decoded::SegmentMetadata { entries, .. } => {
                    entries.get("k").map(String::as_str) == Some("v")
                }
                _ => false,
            });
            assert!(has_metadata, "{}: expected SegmentMetadata", file.display());
        }
    }

    #[test]
    fn test_dynamic_metadata_merged_on_rotation() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .segment_metadata(vec![("service".into(), "myapp".into())])
            .build()
            .unwrap();

        // Simulate the flush thread merging static + runtime→worker entries.
        let mut merged = writer.segment_metadata().to_vec();
        merged.push(("runtime.main".into(), "0,1,2,3".into()));
        writer.update_segment_metadata(merged);

        // Write enough events to trigger rotation — rotated segments should
        // contain both static and dynamic metadata.
        for _ in 0..4 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "bin"))
            .collect();
        files.sort();
        assert!(files.len() >= 2, "expected at least 2 files from rotation");

        // First segment was constructed before update_dynamic_metadata, so
        // it only has static metadata. Rotated segments have both.
        for file in &files[1..] {
            let all_events = decode_all(&std::fs::read(file).unwrap());
            let meta: Vec<_> = all_events
                .iter()
                .filter_map(|e| match e {
                    Decoded::SegmentMetadata { entries, .. } => Some(entries.clone()),
                    _ => None,
                })
                .collect();
            // One written when the segment opened, one when it was sealed.
            assert_eq!(
                meta.len(),
                2,
                "{}: expected 2 metadata events",
                file.display()
            );
            assert!(
                meta[0].get("service").map(String::as_str) == Some("myapp"),
                "{}: missing static metadata",
                file.display()
            );
            assert!(
                meta[0].get("runtime.main").map(String::as_str) == Some("0,1,2,3"),
                "{}: missing dynamic runtime worker metadata",
                file.display()
            );
        }
    }

    #[test]
    fn test_segment_metadata_empty_entries() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trace.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();

        let all_events = decode_all(&std::fs::read(writer.current_active_path()).unwrap());
        let data_count = all_events
            .iter()
            .filter(|e| matches!(e, Decoded::Data { .. }))
            .count();
        assert_eq!(data_count, 1);
        // Metadata should be present and carry only the built-in dial9.dial9-tokio-telemetry.version entry
        // (no user-supplied entries via single_file()).
        let metadata: Vec<_> = all_events
            .iter()
            .filter_map(|e| match e {
                Decoded::SegmentMetadata { entries, .. } => Some(entries),
                _ => None,
            })
            .collect();
        assert_eq!(metadata.len(), 1);
        assert_eq!(
            metadata[0].get(DIAL9_VERSION_KEY).map(String::as_str),
            Some(DIAL9_VERSION_VALUE)
        );
    }

    /// When the background worker has renamed a sealed `.bin` to `.bin.gz`,
    /// eviction should clean up the `.gz` variant instead of silently leaking it.
    #[test]
    fn test_eviction_removes_gz_variant() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let max_file_size = one_event;
        // Budget fits many files so segment 0 is not immediately evicted.
        let max_total_size = max_file_size * 100;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(max_file_size)
            .max_total_size(max_total_size)
            .build()
            .unwrap();

        // Write two batches: the first fills segment 0, the second triggers
        // rotation (sealing segment 0 as trace.0.bin) and starts segment 1.
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        // Segment 0 is now sealed as trace.0.bin.

        // Simulate the background worker renaming trace.0.bin → trace.0.bin.gz.
        let seg0 = dir.path().join("trace.0.bin");
        let seg0_gz = dir.path().join("trace.0.bin.gz");
        assert!(seg0.exists(), "trace.0.bin should exist after rotation");
        std::fs::rename(&seg0, &seg0_gz).unwrap();

        // Now shrink the budget so the next rotation triggers eviction of
        // segment 0 (which has been renamed to .bin.gz on disk).
        writer.max_total_size = max_file_size;
        for _ in 0..3 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        // The .bin.gz file should have been cleaned up by eviction.
        assert!(!seg0_gz.exists(), "trace.0.bin.gz should have been evicted");
    }

    /// Eviction must never drop below the most-recent segment, even when that
    /// single segment alone exceeds `max_total_size`. In that case it retains
    /// the segment on disk (so on-disk usage legitimately exceeds the budget)
    /// and signals "stop writing" by transitioning to `Finished`.
    ///
    /// This is the floor that makes an end-to-end `on-disk bytes <=
    /// max_total_size` assertion unsound — see `tests/writeback_no_leaked_gz.rs`.
    #[test]
    fn test_eviction_keeps_most_recent_segment_when_over_budget() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        // No rotation (huge per-file size) so the single active segment is the
        // only one; a budget smaller than one segment forces the floor.
        let max_file_size = u64::MAX;
        let max_total_size = one_event / 2;
        assert!(
            max_total_size < one_event,
            "test setup: budget must be smaller than a single segment"
        );
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(max_file_size)
            .max_total_size(max_total_size)
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        // The lone active segment already exceeds the total budget.
        assert!(
            writer.total_size() > u128::from(max_total_size),
            "single segment ({}) should exceed budget ({max_total_size})",
            writer.total_size()
        );

        // Eviction has no closed segments to drop and must NOT delete the
        // current (most-recent) segment. It signals "stop" instead.
        writer.evict_oldest().unwrap();

        assert!(
            matches!(writer.state, WriterState::Finished),
            "writer should stop once even the most-recent segment exceeds budget"
        );
        // The most-recent segment is retained on disk despite exceeding the
        // budget — eviction never drops below one segment.
        assert!(
            std::path::Path::new(&writer.current_active_path()).exists(),
            "the most-recent segment must not be evicted"
        );
        assert!(
            total_disk_usage(dir.path()) > max_total_size,
            "retained segment is expected to push on-disk usage over the budget"
        );
    }

    // ---- Time-based rotation tests ----

    #[test]
    fn test_rotation_deadline_handles_unrepresentable_period() {
        let now = Instant::now();
        let period = Duration::from_secs(60);
        assert_eq!(
            DiskBuffer::next_rotation_from(now, period),
            Some(now.checked_add(period).unwrap())
        );
        assert_eq!(DiskBuffer::next_rotation_from(now, Duration::MAX), None);
        assert_eq!(
            DiskBuffer::next_rotation_from(now, Duration::from_secs(u64::MAX)),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_unrepresentable_rotation_period_keeps_periodic_drains() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let period = Duration::from_secs(u64::MAX);
        let mut disk = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(1_000_000)
            .rotation_period(period)
            .build()
            .unwrap();
        let mut memory = MemoryBuffer::builder()
            .max_total_size(1_000_000)
            .rotation_period(period)
            .build()
            .unwrap();
        assert_eq!(disk.next_rotation_time, None);
        assert_eq!(memory.next_rotation_time, None);
        disk.write_encoded_batch(&test_batch()).unwrap();
        memory.write_encoded_batch(&test_batch()).unwrap();

        tokio::time::advance(Duration::from_secs(31)).await;

        fn check_drain<M: BufferMode>(writer: &mut SegmentWriter<M>) {
            assert!(writer.should_drain());
            assert!(!writer.drained().unwrap());
            assert!(!writer.should_drain());
            assert_eq!(writer.next_index.get(), 1);
            writer.finalize().unwrap();
        }
        check_drain(&mut disk);
        check_drain(&mut memory);
    }

    #[tokio::test(start_paused = true)]
    async fn test_time_rotation_triggers_on_expired_boundary() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        let initial_index = writer.next_index.get();

        // Advance past the 60s boundary
        tokio::time::advance(Duration::from_secs(61)).await;

        // Time-based rotation is now driven by drained(), not write_encoded_batch.
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.drained().unwrap();

        assert!(
            writer.next_index.get() > initial_index,
            "expected time-based rotation to trigger"
        );
        writer.finalize().unwrap();

        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 2);
    }

    /// The first rotation must happen exactly `rotation_period` after the writer
    /// is created, not earlier due to wall-clock alignment. Starting at a non-aligned
    /// wall-clock time (UNIX_EPOCH + 22s) with a 60s period and advancing 50s must
    /// NOT rotate. So only 50s of monotonic time have elapsed since the writer started.
    #[tokio::test(start_paused = true)]
    async fn test_first_rotation_uses_monotonic_period_not_wallclock_alignment() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let start_wall = std::time::UNIX_EPOCH + Duration::from_secs(22);
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(start_wall));

        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        let initial_index = writer.next_index.get();

        // 50s of monotonic time have elapsed under the 60s period, so no rotation.
        // On the old wall-clock-aligned implementation this would advance past the
        // 60s wall-clock boundary (22s + 50s = 72s ≥ 60s) and incorrectly rotate.
        tokio::time::advance(Duration::from_secs(50)).await;

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.drained().unwrap();

        assert_eq!(
            writer.next_index.get(),
            initial_index,
            "rotation must not fire before one full rotation_period of monotonic time has elapsed",
        );

        // after the period DOES elapse, rotation fires.
        tokio::time::advance(Duration::from_secs(11)).await;
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.drained().unwrap();
        assert!(
            writer.next_index.get() > initial_index,
            "rotation should fire once a full rotation_period of monotonic time has elapsed",
        );

        writer.finalize().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn test_time_rotation_skips_when_no_real_events() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        // Advance past the boundary without writing any events
        tokio::time::advance(Duration::from_secs(120)).await;

        let empty_batch = Batch::new(vec![], 0);
        writer.write_encoded_batch(&empty_batch).unwrap();

        assert_eq!(
            writer.next_index.get(),
            1,
            "should not rotate when no real events exist"
        );
        writer.finalize().unwrap();
    }

    #[test]
    fn test_size_rotation_still_works_with_time_disabled() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .rotation_period(std::time::Duration::MAX)
            .build()
            .unwrap();

        for _ in 0..3 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn test_time_rotation_respects_eviction_budget() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(one_event * 3)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(61)).await;
            writer.write_encoded_batch(&test_batch()).unwrap();
            writer.drained().unwrap();
        }
        writer.finalize().unwrap();

        assert!(
            total_disk_usage(dir.path()) <= one_event * 3,
            "disk usage should stay within budget"
        );
    }

    #[test]
    fn test_builder_rotation_period_default() {
        let dir = TempDir::new().unwrap();
        let writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(100_000)
            .build()
            .unwrap();
        assert_eq!(writer.rotation_period, DEFAULT_ROTATION_PERIOD);
    }

    #[test]
    fn test_new_uses_default_rotation_period() {
        let dir = TempDir::new().unwrap();
        let writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(100_000)
            .build()
            .unwrap();
        assert_eq!(writer.rotation_period, DEFAULT_ROTATION_PERIOD);
    }

    #[tokio::test(start_paused = true)]
    async fn test_finalize_after_time_rotation() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        tokio::time::advance(Duration::from_secs(61)).await;
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.drained().unwrap();
        writer.finalize().unwrap();

        let total: usize = (0..10)
            .map(|i| {
                let f = rotating_file(&base, i);
                if std::path::Path::new(&f).exists() {
                    read_trace_events(&f).len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_stale_boundary_does_not_rotate_first_event() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        // Advance well past the boundary with no events
        tokio::time::advance(Duration::from_secs(300)).await;

        // First event after the gap — should NOT trigger rotation
        writer.write_encoded_batch(&test_batch()).unwrap();
        assert_eq!(
            writer.next_index.get(),
            1,
            "first event after idle gap should not trigger immediate rotation"
        );

        // Second event shortly after — still within the new boundary
        writer.write_encoded_batch(&test_batch()).unwrap();
        assert_eq!(
            writer.next_index.get(),
            1,
            "second event should still be in the same segment"
        );

        writer.finalize().unwrap();

        let events = read_trace_events(&rotating_file(&base, 0));
        assert_eq!(events.len(), 2, "both events should be in segment 0");
    }

    /// `segment.complete` from the last metadata event in a sealed segment.
    fn seal_verdict(path: &str) -> Option<String> {
        let all = decode_all(&std::fs::read(path).unwrap());
        let entries = all
            .iter()
            .rev()
            .find_map(|e| match e {
                Decoded::SegmentMetadata { entries, .. } => Some(entries.clone()),
                _ => None,
            })
            .expect("sealed segment has metadata");
        entries.get(SEGMENT_COMPLETE_KEY).cloned()
    }

    /// A segment that overflows `max_file_size` records the undrained seal,
    /// and its successor records that it inherited the buffered events.
    #[test]
    fn test_seal_metadata_records_an_overflow_and_its_successor() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(2_000)
            .max_total_size(10_000_000)
            .rotation_period(Duration::from_secs(600))
            .build()
            .unwrap();

        // Nothing drives should_drain here, so only maybe_rotate can rotate.
        for _ in 0..10_000 {
            if writer.next_index.get() > 1 {
                break;
            }
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        assert_eq!(writer.next_index.get(), 2, "expected an overflow rotation");

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.rotate(SealKind::Drained).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.finalize().unwrap();

        let t = |b: bool| Some(b.to_string());
        assert_eq!(
            seal_verdict(&rotating_file(&base, 0)),
            t(false),
            "overflowed"
        );
        assert_eq!(
            seal_verdict(&rotating_file(&base, 1)),
            t(false),
            "sealed cleanly, but holds the events segment 0 lost"
        );
        assert_eq!(
            seal_verdict(&rotating_file(&base, 2)),
            t(true),
            "a clean seal after a clean one"
        );
    }

    #[test]
    fn test_seal_metadata_keeps_the_segment_entries() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(10_000_000)
            .segment_metadata(vec![("service".into(), "checkout-api".into())])
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.finalize().unwrap();

        let all = decode_all(&std::fs::read(rotating_file(&base, 0)).unwrap());
        let last = all
            .iter()
            .rev()
            .find_map(|e| match e {
                Decoded::SegmentMetadata { entries, .. } => Some(entries.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            last.get("service").map(String::as_str),
            Some("checkout-api")
        );
        assert_eq!(
            last.get(DIAL9_VERSION_KEY).map(String::as_str),
            Some(DIAL9_VERSION_VALUE)
        );
        assert_eq!(
            last.get(SEGMENT_COMPLETE_KEY).map(String::as_str),
            Some("true")
        );
    }

    /// Rotating from `drained()` leaves both segments complete.
    #[tokio::test(start_paused = true)]
    async fn test_seal_metadata_records_a_drained_rotation() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(10_000_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(writer.drained().unwrap(), "deadline passed, should rotate");
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.finalize().unwrap();

        let clean = Some("true".to_string());
        assert_eq!(seal_verdict(&rotating_file(&base, 0)), clean);
        assert_eq!(seal_verdict(&rotating_file(&base, 1)), clean);
    }

    fn test_writer(dir: &TempDir) -> DiskBuffer {
        DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(10_000_000)
            .rotation_period(Duration::from_secs(60))
            .adaptive_rotation(AdaptiveRotationConfig::default())
            .build()
            .unwrap()
    }

    #[test]
    fn test_rotation_period_is_fixed_without_a_config() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(10_000_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();
        assert_eq!(writer.current_period, Duration::from_secs(60));
        assert_eq!(writer.drain_interval(), DrainInterval::MAX);

        writer.adapt_rotation_period(8_000_000, Duration::from_secs(1));

        assert_eq!(writer.current_period, Duration::from_secs(60));
    }

    #[test]
    fn test_adaptive_rotation_starts_at_the_floor() {
        let dir = TempDir::new().unwrap();
        let writer = test_writer(&dir);
        assert_eq!(writer.current_period, DEFAULT_MIN_ROTATION_PERIOD);
        assert_eq!(
            writer.drain_interval(),
            DrainInterval::new(DEFAULT_MIN_ROTATION_PERIOD)
        );
    }

    /// A quiet segment earns a longer period, but only one step at a time, and
    /// the drain interval follows it up.
    #[test]
    fn test_rotation_period_grows_one_step_at_a_time() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);

        writer.adapt_rotation_period(100, Duration::from_secs(60));
        assert_eq!(writer.current_period, DEFAULT_MIN_ROTATION_PERIOD * 2);
        assert_eq!(
            writer.drain_interval(),
            DrainInterval::new(DEFAULT_MIN_ROTATION_PERIOD * 2)
        );

        writer.adapt_rotation_period(100, Duration::from_secs(60));
        assert_eq!(writer.current_period, DEFAULT_MIN_ROTATION_PERIOD * 4);
    }

    /// Repeated growth stops at the ceiling.
    #[test]
    fn test_rotation_period_grows_to_the_ceiling() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        for _ in 0..10 {
            writer.adapt_rotation_period(100, Duration::from_secs(60));
        }
        assert_eq!(writer.current_period, Duration::from_secs(60));
    }

    #[test]
    fn test_rotation_period_growth_saturates_on_overflow() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        writer.current_period = Duration::MAX;
        writer.adaptive_rotation =
            Some(AdaptiveRotationConfig::default().max_period(Duration::MAX));

        writer.adapt_rotation_period(80_000, Duration::from_secs(10));

        assert_eq!(writer.current_period, Duration::from_secs(10));
    }

    #[test]
    fn test_seal_counters_saturate_on_overflow() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        writer.seals.segments_sealed_clean = u64::MAX;
        writer.seals.segments_sealed_undrained = u64::MAX;

        writer.count_seal(SealKind::Drained);
        writer.count_seal(SealKind::Overflow);

        assert_eq!(writer.seals.segments_sealed_clean, u64::MAX);
        assert_eq!(writer.seals.segments_sealed_undrained, u64::MAX);
    }

    #[test]
    fn test_dropped_event_counter_saturates_on_overflow() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        writer.finalize().unwrap();
        writer.dropped_events = u64::MAX;

        writer.write_encoded_batch(&test_batch()).unwrap();

        assert_eq!(writer.dropped_events, u64::MAX);
    }

    /// A shorter period applies in full at the next rotation.
    #[test]
    fn test_rotation_period_shrinks_in_one_step() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        writer.current_period = Duration::from_secs(40);

        // The segment closed on the 80 KB target after 10s, so the estimate is
        // 10s: a shrink from 40s, and shrinks are not capped.
        writer.adapt_rotation_period(80_000, Duration::from_secs(10));

        assert_eq!(writer.current_period, Duration::from_secs(10));
        assert_eq!(
            writer.drain_interval(),
            DrainInterval::new(Duration::from_secs(10))
        );
    }

    #[test]
    fn test_rotation_period_clamps_to_floor() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        writer.current_period = Duration::from_secs(40);
        writer.adapt_rotation_period(8_000_000, Duration::from_secs(1));
        assert_eq!(writer.current_period, DEFAULT_MIN_ROTATION_PERIOD);
    }

    /// An empty or zero-length segment carries no rate, so the estimate holds.
    #[test]
    fn test_rotation_period_ignores_unusable_samples() {
        let dir = TempDir::new().unwrap();
        let mut writer = test_writer(&dir);
        writer.current_period = Duration::from_secs(12);

        writer.adapt_rotation_period(0, Duration::from_secs(10));
        writer.adapt_rotation_period(80_000, Duration::ZERO);

        assert_eq!(writer.current_period, Duration::from_secs(12));
    }

    /// The config's own bounds win over the writer's `rotation_period`.
    #[test]
    fn test_rotation_period_honours_the_configured_bounds() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(10_000_000)
            .rotation_period(Duration::from_secs(60))
            .adaptive_rotation(
                AdaptiveRotationConfig::default()
                    .min_period(Duration::from_secs(1))
                    .max_period(Duration::from_secs(4))
                    .target_bytes(50_000),
            )
            .build()
            .unwrap();
        assert_eq!(writer.current_period, Duration::from_secs(1));
        assert_eq!(writer.target_segment_bytes(), 50_000);

        for _ in 0..10 {
            writer.adapt_rotation_period(100, Duration::from_secs(60));
        }
        assert_eq!(writer.current_period, Duration::from_secs(4));
    }

    /// Drives the writer in 5 ms ticks, at a byte rate that fills `max_file_size`
    /// well inside the 60 s ceiling. Every segment should still be sealed by its
    /// rotation deadline.
    #[tokio::test(start_paused = true)]
    async fn test_adaptive_rotation_keeps_segments_off_the_size_path() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let max_file_size = 100_000;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(max_file_size)
            .max_total_size(100_000_000)
            .rotation_period(Duration::from_secs(60))
            .adaptive_rotation(AdaptiveRotationConfig::default())
            .build()
            .unwrap();

        // 120 s of 5 ms ticks, one batch each.
        for _ in 0..24_000 {
            writer.write_encoded_batch(&test_batch()).unwrap();
            tokio::time::advance(Duration::from_millis(5)).await;
            if writer.should_drain() {
                writer.drained().unwrap();
            }
        }
        writer.finalize().unwrap();

        assert!(
            writer.next_index.get() > 2,
            "expected several rotations, got {}",
            writer.next_index.get()
        );
        for i in 0..writer.next_index.get() {
            let Ok(meta) = std::fs::metadata(rotating_file(&base, i)) else {
                continue;
            };
            assert!(
                meta.len() <= max_file_size,
                "segment {i} reached {} bytes, over max_file_size",
                meta.len()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_adaptive_rotation_covers_memory_mode() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let mut writer = MemoryBuffer::builder()
            .max_total_size(100_000_000)
            .max_segment_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .adaptive_rotation(AdaptiveRotationConfig::default())
            .build()
            .unwrap();

        for _ in 0..24_000 {
            writer.write_encoded_batch(&test_batch()).unwrap();
            tokio::time::advance(Duration::from_millis(5)).await;
            if writer.should_drain() {
                writer.drained().unwrap();
            }
        }
        writer.finalize().unwrap();

        let seals = writer.seal_counts();
        assert!(
            seals.segments_sealed_clean > 2,
            "expected several rotations, got {}",
            seals.segments_sealed_clean
        );
        assert_eq!(
            seals.segments_sealed_undrained, 0,
            "every segment should be sealed by its rotation deadline"
        );
    }

    /// `single_file` disables rotation, so nothing adapts it.
    #[test]
    fn test_single_file_period_never_adapts() {
        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::single_file(dir.path().join("trace.bin")).unwrap();
        writer.adapt_rotation_period(8_000_000, Duration::from_secs(1));
        assert_eq!(writer.current_period, Duration::MAX);
    }

    #[test]
    fn test_clock_sync_precedes_first_data_event() {
        use crate::sealed::LEGACY_EPOCH_NS_FLOOR;

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let data = std::fs::read(rotating_file(&base, 0)).unwrap();
        let all = decode_all(&data);

        // ClockSync must precede the first data event so a streaming
        // decoder never sees a data timestamp without an anchor.
        let first_data_idx = all
            .iter()
            .position(|e| matches!(e, Decoded::Data { .. }))
            .expect("expected at least one data event");
        let first_clock_sync_idx = all
            .iter()
            .position(|e| matches!(e, Decoded::ClockSync { .. }))
            .expect("expected a ClockSyncEvent in the file");
        assert!(first_clock_sync_idx < first_data_idx);

        match &all[first_clock_sync_idx] {
            Decoded::ClockSync { realtime_ns, .. } => {
                assert!(*realtime_ns >= LEGACY_EPOCH_NS_FLOOR);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn test_segment_metadata_timestamp_is_monotonic_scale() {
        use crate::sealed::LEGACY_EPOCH_NS_FLOOR;

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let data = std::fs::read(rotating_file(&base, 0)).unwrap();
        let all = decode_all(&data);

        // SegmentMetadata.timestamp_ns should remain monotonic-scale,
        // not epoch wall-clock.
        let seg_ts = all
            .iter()
            .find_map(|e| match e {
                Decoded::SegmentMetadata { timestamp_ns, .. } => Some(*timestamp_ns),
                _ => None,
            })
            .expect("SegmentMetadata");
        assert!(
            seg_ts < LEGACY_EPOCH_NS_FLOOR,
            "SegmentMetadata.timestamp_nanos ({seg_ts}) should be monotonic-scale"
        );
    }

    #[test]
    fn test_clock_sync_written_in_every_rotated_file() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        for _ in 0..5 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "bin"))
            .collect();
        files.sort();
        assert!(files.len() >= 2, "expected at least 2 files from rotation");

        for file in &files {
            let all = decode_all(&std::fs::read(file).unwrap());
            let has_clock_sync = all.iter().any(|e| matches!(e, Decoded::ClockSync { .. }));
            assert!(
                has_clock_sync,
                "{}: expected ClockSyncEvent",
                file.display()
            );
        }
    }

    /// A hand-built legacy-shaped buffer (SegmentMetadata + data event,
    /// no ClockSyncEvent) must still round-trip through the decoder.
    #[test]
    fn test_legacy_trace_without_clock_sync_still_decodes() {
        let mut enc = Encoder::new_to(Vec::new()).unwrap();
        enc.write(&SegmentMetadataEvent {
            timestamp_ns: 1,
            entries: vec![("k".into(), "v".into())],
        })
        .unwrap();
        enc.write(&TestEvent {
            timestamp_ns: 1000,
            value: 0,
        })
        .unwrap();
        let buf = enc.into_inner();

        let all = decode_all(&buf);
        assert!(
            all.iter().any(|e| matches!(e, Decoded::Data { .. })),
            "expected data event to decode"
        );
        assert!(
            !all.iter().any(|e| matches!(e, Decoded::ClockSync { .. })),
            "legacy trace must not contain ClockSync"
        );
    }

    #[test]
    fn test_clock_sync_offset_recovers_wall_clock_for_recent_event() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .build()
            .unwrap();

        // Use a real monotonic reading so reconstruction lands near now.
        let park_ts = crate::clock::clock_monotonic_ns();
        let mut enc = Encoder::new_to(Vec::new()).unwrap();
        enc.write(&TestEvent {
            timestamp_ns: park_ts,
            value: 0,
        })
        .unwrap();
        writer
            .write_encoded_batch(&Batch::new(enc.into_inner(), 1))
            .unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let all = decode_all(&std::fs::read(rotating_file(&base, 0)).unwrap());

        let (sync_mono, sync_real) = all
            .iter()
            .find_map(|e| match e {
                Decoded::ClockSync {
                    timestamp_ns,
                    realtime_ns,
                } => Some((*timestamp_ns, *realtime_ns)),
                _ => None,
            })
            .expect("ClockSync");
        let park_from_file = all
            .iter()
            .find_map(|e| match e {
                Decoded::Data { timestamp_ns } => Some(*timestamp_ns),
                _ => None,
            })
            .expect("data event");

        let offset = sync_real as i128 - sync_mono as i128;
        let reconstructed_wall_ns = park_from_file as i128 + offset;
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i128;
        let diff = (reconstructed_wall_ns - now_ns).abs();
        assert!(
            diff < 5_000_000_000,
            "reconstructed wall clock {reconstructed_wall_ns} diverges from now {now_ns} by {diff}ns"
        );
    }

    /// S3-style metadata set via `update_segment_metadata` before any events
    /// are written must appear in the segment's SegmentMetadata event.
    #[test]
    fn test_update_segment_metadata_appears_in_trace() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .build()
            .unwrap();

        // Simulate the recorder builder setting S3 metadata
        writer.update_segment_metadata(vec![
            ("bucket".into(), "my-bucket".into()),
            ("service_name".into(), "my-svc".into()),
        ]);

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let all = decode_all(&std::fs::read(rotating_file(&base, 0)).unwrap());
        let metadata: Vec<_> = all
            .iter()
            .filter_map(|e| match e {
                Decoded::SegmentMetadata { entries, .. } => Some(entries.clone()),
                _ => None,
            })
            .collect();
        assert!(!metadata.is_empty(), "expected SegmentMetadata event");
        assert!(
            metadata.last().unwrap().get("bucket").map(String::as_str) == Some("my-bucket"),
            "S3 metadata should be in segment"
        );
        assert!(
            metadata
                .last()
                .unwrap()
                .get("service_name")
                .map(String::as_str)
                == Some("my-svc"),
            "S3 metadata should be in segment"
        );
    }

    /// Simulates the flush loop pattern: S3 metadata is set once, then
    /// runtime entries are merged repeatedly. S3 metadata must survive.
    #[test]
    fn test_merge_preserves_s3_metadata_across_runtime_updates() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(100_000)
            .build()
            .unwrap();

        // Step 1: S3 metadata set (like the recorder builder)
        writer.update_segment_metadata(vec![
            ("bucket".into(), "my-bucket".into()),
            ("service_name".into(), "my-svc".into()),
        ]);

        // Step 2: flush loop merges only runtime entries — S3 metadata
        // set in step 1 must be preserved by the merge logic.
        writer.update_segment_metadata(vec![("runtime.main".into(), "0,1".into())]);

        // Write enough to trigger rotation
        for _ in 0..4 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let mut files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "bin"))
            .collect();
        files.sort();
        assert!(files.len() >= 2, "expected rotation");

        // Rotated segments should contain both S3 and runtime metadata
        for file in &files[1..] {
            let all = decode_all(&std::fs::read(file).unwrap());
            let meta: Vec<_> = all
                .iter()
                .filter_map(|e| match e {
                    Decoded::SegmentMetadata { entries, .. } => Some(entries.clone()),
                    _ => None,
                })
                .collect();
            let last = meta.last().expect("expected SegmentMetadata");
            assert!(
                last.get("bucket").map(String::as_str) == Some("my-bucket"),
                "{}: S3 metadata lost after merge",
                file.display()
            );
            assert!(
                last.get("runtime.main").map(String::as_str) == Some("0,1"),
                "{}: runtime metadata missing",
                file.display()
            );
        }
    }

    /// Repeated calls to `update_segment_metadata` with identical entries
    /// should not set `need_metadata`, avoiding redundant writes.
    #[test]
    fn test_update_segment_metadata_no_op_when_unchanged() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .build()
            .unwrap();

        let entries = vec![("k".into(), "v".into())];
        writer.update_segment_metadata(entries.clone());
        // First batch writes metadata
        writer.write_encoded_batch(&test_batch()).unwrap();

        // Same entries again — should be a no-op
        writer.update_segment_metadata(entries.clone());
        // Second batch should NOT write another metadata event
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let all = decode_all(&std::fs::read(rotating_file(&base, 0)).unwrap());
        let metadata_count = all
            .iter()
            .filter(|e| matches!(e, Decoded::SegmentMetadata { .. }))
            .count();

        assert_eq!(
            metadata_count, 2,
            "identical update_segment_metadata should not trigger another write"
        );
    }

    /// The crates.io version of the writer's crate is embedded in every
    /// segment's metadata under `dial9.dial9-tokio-telemetry.version`. Regression test for
    /// https://github.com/dial9-rs/dial9/issues/423.
    #[test]
    fn test_dial9_version_in_segment_metadata() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trace.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let sealed = dir.path().join("trace.0.bin");
        let all = decode_all(&std::fs::read(&sealed).unwrap());
        let version_value = all.iter().find_map(|e| match e {
            Decoded::SegmentMetadata { entries, .. } => entries.get(DIAL9_VERSION_KEY).cloned(),
            _ => None,
        });
        assert_eq!(
            version_value.as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "expected dial9.dial9-tokio-telemetry.version entry matching CARGO_PKG_VERSION"
        );
    }

    /// The process's available logical CPU capacity is embedded in every
    /// segment's metadata when the platform can report it.
    #[test]
    fn test_available_parallelism_in_segment_metadata() {
        let expected = std::thread::available_parallelism().map(|n| n.get().to_string());
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("trace.bin");
        let mut writer = DiskBuffer::single_file(&path).unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let sealed = dir.path().join("trace.0.bin");
        let all = decode_all(&std::fs::read(&sealed).unwrap());
        let value = all.iter().find_map(|e| match e {
            Decoded::SegmentMetadata { entries, .. } => {
                entries.get(PROCESS_AVAILABLE_PARALLELISM_KEY).cloned()
            }
            _ => None,
        });
        match expected {
            Ok(expected) => assert_eq!(
                value.as_deref(),
                Some(expected.as_str()),
                "expected process.available_parallelism entry matching std::thread::available_parallelism()"
            ),
            Err(_) => assert!(
                value.is_none(),
                "process.available_parallelism should be omitted when available_parallelism() fails"
            ),
        }
    }

    /// User-supplied `dial9.dial9-tokio-telemetry.version` entries win over the built-in default,
    /// both at builder time and via `update_segment_metadata`.
    #[test]
    fn test_dial9_version_user_override_wins() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100_000)
            .segment_metadata(vec![(DIAL9_VERSION_KEY.into(), "builder-override".into())])
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        // Rotate and then runtime-override on the next segment.
        writer.rotate(SealKind::Drained).unwrap();
        writer.update_segment_metadata(vec![(DIAL9_VERSION_KEY.into(), "runtime-override".into())]);
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        writer.finalize().unwrap();

        let read_version = |idx: u32| -> String {
            let all = decode_all(&std::fs::read(rotating_file(&base, idx)).unwrap());
            all.iter()
                .find_map(|e| match e {
                    Decoded::SegmentMetadata { entries, .. } => {
                        entries.get(DIAL9_VERSION_KEY).cloned()
                    }
                    _ => None,
                })
                .expect("expected dial9.dial9-tokio-telemetry.version entry")
        };
        assert_eq!(read_version(0), "builder-override");
        assert_eq!(read_version(1), "runtime-override");
    }

    /// Regression test for https://github.com/dial9-rs/dial9/issues/386
    ///
    /// If the `.active` file is removed externally (e.g. by an operator,
    /// log-rotation tool, or container teardown) the flush loop calls
    /// `drained()` → `rotate()` → `fs::rename(.active, .bin)` which fails
    /// with `NotFound`. Without recovery, `next_drain_time` is never
    /// advanced, so `should_drain()` returns true on every subsequent
    /// 5ms tick and the flush thread busy-loops.
    ///
    /// `drained()` must recover by abandoning the missing segment, opening a
    /// fresh one, and advancing the drain/rotation timers.
    #[tokio::test(start_paused = true)]
    async fn test_drained_recovers_when_active_file_deleted() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();

        // Simulate external deletion of the .active file.
        let active_path = writer.current_active_path().to_owned();
        assert!(active_path.exists());
        std::fs::remove_file(&active_path).unwrap();

        // Cross the rotation boundary so drained() will try to rotate.
        tokio::time::advance(Duration::from_secs(61)).await;

        assert!(writer.should_drain(), "should_drain should fire");

        // drained() must succeed despite the missing .active file. Returning
        // an error here is what causes the flush thread to busy-loop because
        // the timers are never advanced.
        writer
            .drained()
            .expect("drained() must recover from missing .active file");

        // After recovery, should_drain() must return false — otherwise the
        // flush thread would spin calling drained() every 5ms.
        assert!(
            !writer.should_drain(),
            "should_drain must return false after recovery (otherwise flush loop spins)"
        );

        // The writer must still be usable: a fresh active file exists and
        // subsequent writes succeed.
        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();
        assert!(
            writer.current_active_path().exists(),
            "writer must have a fresh active file after recovery"
        );

        writer.finalize().unwrap();
    }

    /// Companion to `test_drained_recovers_when_active_file_deleted` covering
    /// the more realistic case where the entire trace directory has been
    /// removed (e.g. `rm -rf /var/log/dial9/`). Both the rename AND the
    /// `File::create` for the new segment fail with `NotFound`. `drained()`
    /// must still advance timers so `should_drain()` stops firing — the
    /// writer can transition to `Finished`, but the flush loop must NOT
    /// busy-spin.
    #[tokio::test(start_paused = true)]
    async fn test_drained_recovers_when_parent_dir_deleted() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let trace_dir = dir.path().join("traces");
        std::fs::create_dir_all(&trace_dir).unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(&trace_dir)
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();

        writer.write_encoded_batch(&test_batch()).unwrap();
        writer.flush().unwrap();

        std::fs::remove_dir_all(&trace_dir).unwrap();
        assert!(!writer.current_active_path().exists());

        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(writer.should_drain());

        // `drained()` may surface the underlying error, but the critical
        // invariant is that `should_drain()` must NOT fire on the next tick —
        // otherwise the flush thread busy-loops.
        let _ = writer.drained();
        assert!(
            !writer.should_drain(),
            "should_drain must return false after a failed rotation \
             (otherwise the flush loop spins on every 5ms tick)"
        );

        // Subsequent drained() calls must not re-fire either.
        tokio::time::advance(Duration::from_millis(5)).await;
        let _ = writer.drained();
        assert!(!writer.should_drain());
    }

    /// A drain rotation whose seal fails with an error other than `NotFound`
    /// leaves the writer `Finished`. Once the next drain deadline passes,
    /// `should_drain()` must stay false, or the flush loop bumps the drain
    /// epoch and calls `drained()` every other cycle (#1109).
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn test_failed_drain_seal_stops_drains() {
        use metrique_timesource::{TimeSource, tokio::set_time_source_for_current_runtime};
        use std::os::unix::fs::PermissionsExt;
        let _guard = set_time_source_for_current_runtime(TimeSource::tokio(std::time::UNIX_EPOCH));

        let dir = TempDir::new().unwrap();
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(u64::MAX)
            .max_total_size(100_000)
            .rotation_period(Duration::from_secs(60))
            .build()
            .unwrap();
        writer.write_encoded_batch(&test_batch()).unwrap();

        // Read-only directory: the `.active -> .bin` rename fails with PermissionDenied
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(writer.should_drain());
        let err = writer.drained().unwrap_err();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(matches!(writer.state, WriterState::Finished));

        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            !writer.should_drain(),
            "a writer finished by a failed seal must not request drains \
             after its deadlines expire"
        );
        assert!(!writer.drained().unwrap());
    }

    /// Across a process restart, retained `.bin`/`.bin.gz` artifacts from the
    /// previous lifetime must count toward `max_total_size`. Without this, a
    /// crash-restart loop grows the trace directory unbounded.
    #[test]
    fn test_restart_seeds_closed_files_and_evicts() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("trace");
        // Lifetime 1: write a few sealed segments.
        let one_event = single_event_file_size();
        {
            let mut w = DiskBuffer::builder()
                .base_path(dir.path())
                .max_file_size(one_event)
                .max_total_size(100_000)
                .build()
                .unwrap();
            for _ in 0..4 {
                w.write_encoded_batch(&test_batch()).unwrap();
            }
            w.finalize().unwrap();
        }
        let bin_count_before = (0..20)
            .filter(|i| std::path::Path::new(&rotating_file(&base, *i)).exists())
            .count();
        assert!(
            bin_count_before >= 2,
            "lifetime 1 should leave multiple sealed segments"
        );

        // Lifetime 2: shrink the budget so existing artifacts must be evicted.
        let new_budget = one_event + 1; // fits ~1 retained segment + the new active one
        let writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(new_budget)
            .build()
            .unwrap();
        // Discovery + immediate evict_oldest should have shed older segments.
        assert!(
            total_disk_usage(dir.path()) <= new_budget,
            "disk usage exceeds shrunk budget after restart: {}",
            total_disk_usage(dir.path())
        );
        // Next active index must not collide with retained segments.
        let next_active_path = writer.current_active_path();
        assert!(next_active_path.exists());
        assert!(
            next_active_path
                .to_str()
                .is_some_and(|s| s.ends_with(".bin.active"))
        );
    }

    /// Stale `.active` files from a dead writer can't be processed by the
    /// worker — they must be cleaned up on startup so the next writer doesn't
    /// trip over orphaned indices.
    #[test]
    fn test_restart_discards_stale_active_files() {
        let dir = TempDir::new().unwrap();
        // Simulate an orphan from a previous, crashed writer.
        let orphan = dir.path().join("trace.99.bin.active");
        std::fs::write(&orphan, b"orphaned").unwrap();

        let _w = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(1024)
            .max_total_size(100_000)
            .build()
            .unwrap();
        assert!(
            !orphan.exists(),
            "stale .active should be discarded on construction"
        );
    }

    /// `.bin.gz` write-back siblings must count toward the eviction budget so
    /// post-processing doesn't push retention past the cap.
    #[test]
    fn test_restart_counts_gz_siblings_toward_budget() {
        let dir = TempDir::new().unwrap();
        // Simulate a previous lifetime where WriteBack produced a .bin.gz.
        let bin = dir.path().join("trace.0.bin");
        let gz = dir.path().join("trace.0.bin.gz");
        std::fs::write(&bin, vec![0u8; 4096]).unwrap();
        std::fs::write(&gz, vec![0u8; 1024]).unwrap();

        // Budget too small for both. Restart must evict the whole family.
        let _w = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(100_000)
            .max_total_size(100)
            .build()
            .unwrap();
        assert!(!bin.exists(), ".bin should be evicted under restart budget");
        assert!(!gz.exists(), ".bin.gz must be evicted with its .bin family");
    }

    /// finalize() must run eviction so the final sealed segment counts toward
    /// the budget. Without it, finalize can leave the directory over cap.
    #[test]
    fn test_finalize_evicts_to_budget() {
        let dir = TempDir::new().unwrap();
        let one_event = single_event_file_size();
        let max_total_size = one_event * 2;
        let mut writer = DiskBuffer::builder()
            .base_path(dir.path())
            .max_file_size(one_event)
            .max_total_size(max_total_size)
            .build()
            .unwrap();

        for _ in 0..10 {
            writer.write_encoded_batch(&test_batch()).unwrap();
        }
        writer.finalize().unwrap();

        assert!(
            total_disk_usage(dir.path()) <= max_total_size,
            "finalize must leave disk usage within budget"
        );
    }

    #[test]
    fn in_memory_builder_wires_custom_options() {
        let writer = MemoryBuffer::builder()
            .max_total_size(8 * 1024 * 1024)
            .max_segment_size(64 * 1024)
            .rotation_period(Duration::from_secs(30))
            .segment_metadata(vec![("svc".into(), "test".into())])
            .build()
            .unwrap();
        assert_eq!(writer.max_file_size, 64 * 1024);
        assert_eq!(writer.rotation_period, Duration::from_secs(30));
        assert!(
            writer
                .segment_metadata
                .entries
                .iter()
                .any(|(k, v)| k == "svc" && v == "test")
        );
    }

    #[test]
    fn in_memory_rejects_zero_total_size() {
        let err = MemoryBuffer::new(0).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn in_memory_builder_enforces_3x_segment_min_total_size() {
        let seg: u64 = 2048;
        // Below the boundary: rejected (no room for even one ring slot).
        let err = MemoryBuffer::builder()
            .max_total_size(3 * seg - 1)
            .max_segment_size(seg)
            .build()
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        // At boundary: accepted (1 active + 1 in-flight + 1 ring slot).
        MemoryBuffer::builder()
            .max_total_size(3 * seg)
            .max_segment_size(seg)
            .build()
            .expect("3× segment must be accepted");
    }

    /// End-to-end writer -> worker tests: drive a memory writer through the
    /// real worker pipeline and assert every written event reaches a processor.
    #[cfg(feature = "pipeline")]
    mod mem_e2e_tests {
        use super::*;
        use crate::pipeline::{ProcessError, SegmentData, SegmentProcessor};
        use crate::worker::WorkerLoop;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        /// Captures each processed segment's payload bytes.
        struct CapturingProcessor {
            segments: Arc<Mutex<Vec<Vec<u8>>>>,
        }

        impl CapturingProcessor {
            fn new() -> (Self, Arc<Mutex<Vec<Vec<u8>>>>) {
                let segments = Arc::new(Mutex::new(Vec::new()));
                (
                    Self {
                        segments: segments.clone(),
                    },
                    segments,
                )
            }
        }

        impl SegmentProcessor for CapturingProcessor {
            fn name(&self) -> &'static str {
                "Capture"
            }
            fn process(
                &mut self,
                data: SegmentData,
            ) -> Pin<Box<dyn Future<Output = Result<SegmentData, ProcessError>> + Send + '_>>
            {
                self.segments
                    .lock()
                    .unwrap()
                    .push(data.payload().clone().into_vec());
                Box::pin(async move { Ok(data) })
            }
        }

        /// Exercises the full seam: write -> Fs::Mem seal -> ring -> finalize
        /// (mark_writer_done) -> WorkerLoop::run drain-to-empty -> processor.
        async fn run_mem_e2e(mut writer: MemoryBuffer, events: usize) -> Vec<Vec<u8>> {
            let fs = writer.fs_handle().expect("memory writer exposes its Fs");
            for _ in 0..events {
                writer.write_encoded_batch(&test_batch()).unwrap();
            }
            // Seals the active segment onto the ring and signals writer_done.
            writer.finalize().unwrap();

            let (capture, captured) = CapturingProcessor::new();
            // stop is never cancelled: the loop exits via writer_done only.
            let stop = tokio_util::sync::CancellationToken::new();
            let mut worker = WorkerLoop::new(
                fs,
                Duration::from_millis(5),
                vec![Box::new(capture)],
                stop,
                metrique_writer::sink::DevNullSink::boxed(),
                None,
            )
            .await
            .expect("initialize worker");
            worker.run().await;

            let segments = captured.lock().unwrap();
            segments.clone()
        }

        /// Count decoded payload events across `segments`, dropping the
        /// per-segment metadata/clock-sync framing the writer emits.
        fn count_payload_events(segments: &[Vec<u8>]) -> usize {
            segments
                .iter()
                .flat_map(|s| decode_all(s))
                .filter(|e| matches!(e, Decoded::Data { .. }))
                .count()
        }

        #[tokio::test]
        async fn mem_writer_e2e_delivers_all_events() {
            const EVENTS: usize = 25;

            let segments = run_mem_e2e(MemoryBuffer::new(1 << 20).unwrap(), EVENTS).await;

            assert!(!segments.is_empty(), "worker captured no segments");
            assert_eq!(
                count_payload_events(&segments),
                EVENTS,
                "every written event must reach the processor"
            );
        }

        /// Same, but a tiny `max_segment_size` forces several rotations so the
        /// worker delivers multiple sealed segments.
        #[tokio::test]
        async fn mem_writer_e2e_delivers_all_events_across_rotations() {
            const EVENTS: usize = 60;

            // Huge ring (nothing evicts) + tiny segments (rotate every few batches).
            let writer = MemoryBuffer::builder()
                .max_total_size(16 * 1024 * 1024)
                .max_segment_size(256)
                .build()
                .unwrap();
            let segments = run_mem_e2e(writer, EVENTS).await;

            assert!(
                segments.len() >= 2,
                "tiny segments must force rotation, got {} segment(s)",
                segments.len()
            );
            assert_eq!(
                count_payload_events(&segments),
                EVENTS,
                "every event across all rotated segments must reach the processor"
            );
        }
    }

    /// `is_tmpfs` must agree with the mount table: the filesystem type of the
    /// longest mount point containing the path decides the answer.
    #[cfg(target_os = "linux")]
    #[test]
    fn is_tmpfs_matches_mount_table() {
        let dir = TempDir::new().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        let fstype = mounts
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let _device = fields.next()?;
                let mount_point = fields.next()?;
                let fstype = fields.next()?;
                path.starts_with(mount_point)
                    .then_some((mount_point.len(), fstype))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, fstype)| fstype)
            .expect("root mount must contain the temp dir");
        assert_eq!(is_tmpfs(&path).unwrap(), fstype == "tmpfs");
    }

    /// An empty `base_path` is the current directory and must not error.
    #[cfg(target_os = "linux")]
    #[test]
    fn is_tmpfs_accepts_empty_path() {
        assert!(is_tmpfs(Path::new("")).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn is_tmpfs_errors_on_missing_path() {
        assert!(is_tmpfs(Path::new("/dial9-no-such-dir-for-tmpfs-check")).is_err());
    }
}
