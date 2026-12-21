//! perf_event_open-based CPU sampler backend.
//!
//! Uses the kernel's `perf_event_open` syscall with mmap ring buffers for
//! zero-copy sample delivery. Each event fd has its own ring buffer; samples
//! are parsed via `perf-event-data`.

use std::io;
use std::num::NonZeroUsize;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dial9_core::rate_limited;

use perf_event_data::Record;
use perf_event_data::endian::Little;
use perf_event_data::parse::{ParseConfig, Parser};
use perf_event_open_sys::bindings::{
    PERF_CONTEXT_MAX as PERF_CONTEXT_START_MARKER, PERF_CONTEXT_USER, PERF_COUNT_HW_CPU_CYCLES,
    PERF_COUNT_SW_CONTEXT_SWITCHES, PERF_COUNT_SW_CPU_CLOCK, PERF_COUNT_SW_TASK_CLOCK,
    PERF_FLAG_FD_CLOEXEC, PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_CPU, PERF_SAMPLE_IP,
    PERF_SAMPLE_PERIOD, PERF_SAMPLE_RAW, PERF_SAMPLE_REGS_USER, PERF_SAMPLE_TID, PERF_SAMPLE_TIME,
    PERF_TYPE_HARDWARE, PERF_TYPE_SOFTWARE, PERF_TYPE_TRACEPOINT, perf_event_attr,
};

use super::USER_ADDR_LIMIT;
use super::call_site_addr;
use super::gettid;
use super::ring_buffer::{RingBuffer, page_size};
use crate::sampler::{EventSource, Sample, SamplerConfig};

struct PerfEvent {
    fd: i32,
    ring: RingBuffer,
    /// Thread ID this event is tracking, or 0 for process-wide events.
    tid: i32,
}

impl Drop for PerfEvent {
    fn drop(&mut self) {
        unsafe { perf_event_open_sys::ioctls::DISABLE(self.fd, 0) };
        // RingBuffer::drop handles munmap; closing the fd after munmap is fine on Linux.
        unsafe { libc::close(self.fd) };
    }
}

/// Data pages for a ring holding at least `bytes`. perf requires a power of two.
fn ring_page_count(bytes: NonZeroUsize, page_size: usize) -> io::Result<usize> {
    bytes
        .get()
        .div_ceil(page_size)
        .checked_next_power_of_two()
        // The metadata page and the byte size must fit in `usize` too.
        .filter(|pages| {
            pages
                .checked_add(1)
                .and_then(|p| p.checked_mul(page_size))
                .is_some()
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("perf ring buffer size of {bytes} bytes is too large"),
            )
        })
}

/// `mmap` of a perf ring buffer was refused with `EPERM`: the mapping would
/// exceed the perf mlock budget. Not a `perf_event_open` restriction.
#[derive(Debug)]
pub(super) struct RingMlockBudgetError {
    mmap_bytes: usize,
    /// `kernel.perf_event_mlock_kb`, if readable.
    mlock_kb: Option<u64>,
    /// Soft `RLIMIT_MEMLOCK` in bytes, if readable.
    memlock: Option<libc::rlim_t>,
}

impl RingMlockBudgetError {
    fn for_mmap(mmap_bytes: usize) -> Self {
        let mlock_kb = std::fs::read_to_string("/proc/sys/kernel/perf_event_mlock_kb")
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid, writable `rlimit` for the call's duration.
        let memlock = (unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) } == 0)
            .then_some(limit.rlim_cur);
        Self {
            mmap_bytes,
            mlock_kb,
            memlock,
        }
    }
}

impl std::fmt::Display for RingMlockBudgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "mmap of a {} KiB perf ring buffer failed with EPERM: over the perf mlock budget. \
             Unprivileged perf ring buffers are limited to kernel.perf_event_mlock_kb",
            self.mmap_bytes / 1024
        )?;
        if let Some(kb) = self.mlock_kb {
            write!(f, " ({kb} KiB)")?;
        }
        f.write_str(" per CPU for each user, plus RLIMIT_MEMLOCK")?;
        match self.memlock {
            Some(libc::RLIM_INFINITY) => f.write_str(" (unlimited)")?,
            Some(bytes) => write!(f, " ({} KiB)", bytes / 1024)?,
            None => {}
        }
        f.write_str(
            " for the process. Raise either limit, grant CAP_IPC_LOCK, or use smaller ring \
             buffers. perf_event_open itself succeeded, so this is not the perf_event_paranoid \
             level needed to open events",
        )
    }
}

impl std::error::Error for RingMlockBudgetError {}

/// Open a perf event fd and mmap a ring buffer of `page_count` data pages,
/// enabling it only when `enable` is set. A sampler paused by
/// [`SamplerBackend::disable`] opens new events disabled so a thread that
/// starts tracking during a pause doesn't quietly resume sampling for the
/// whole process.
fn open_perf_event(
    attr: &mut perf_event_attr,
    pid: i32,
    cpu: i32,
    page_count: usize,
    enable: bool,
) -> io::Result<PerfEvent> {
    let page_size = page_size();
    let data_size = page_count * page_size;
    let mmap_size = (page_count + 1) * page_size;

    let fd = unsafe {
        perf_event_open_sys::perf_event_open(
            attr,
            pid,
            cpu,
            -1,
            PERF_FLAG_FD_CLOEXEC as libc::c_ulong,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let base = unsafe {
        libc::mmap(
            ptr::null_mut(),
            mmap_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };

    if base == libc::MAP_FAILED {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        // perf_mmap returns EPERM only when the ring would exceed the mlock
        // budget; a bare EPERM reads like a perf_event_paranoid problem.
        if err.raw_os_error() == Some(libc::EPERM) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                RingMlockBudgetError::for_mmap(mmap_size),
            ));
        }
        return Err(err);
    }

    let ring = unsafe { RingBuffer::new(base as *mut u8, data_size as u64, mmap_size) };

    // `attr.disabled` is set in `build_attr`, so an event only starts counting
    // once this ioctl runs.
    if enable && unsafe { perf_event_open_sys::ioctls::ENABLE(fd, 0) } < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err);
    }

    Ok(PerfEvent { fd, ring, tid: pid })
}

pub(super) struct PerfSamplerImpl {
    events: Vec<PerfEvent>,
    parse_config: ParseConfig<Little>,
    attr: perf_event_attr,
    include_kernel: bool,
    recover_leaf_callers: bool,
    max_tracked_threads: usize,
    /// Data pages per ring buffer.
    page_count: usize,
    /// Samples the kernel dropped on full rings, not yet taken by `take_lost`.
    lost: u64,
    /// Whether `disable` has been called without a matching `enable`. Read by
    /// `track_current_thread` so events opened during a pause stay disabled.
    /// An `AtomicBool` because `disable`/`enable` only take `&self`.
    paused: AtomicBool,
}

impl PerfSamplerImpl {
    pub(super) fn start_for_pid(pid: i32, config: &SamplerConfig) -> io::Result<Self> {
        let mut attr = Self::build_attr(config)?;
        let page_count = ring_page_count(config.ring_buffer_bytes, page_size())?;

        let is_event_based = matches!(
            config.event_source,
            EventSource::SwContextSwitches | EventSource::Tracepoint(_)
        );
        let mut events = Vec::new();

        if is_event_based {
            // Single fd, cpu=-1, pid=target process
            events.push(open_perf_event(&mut attr, pid, -1, page_count, true)?);
        } else {
            // With inherit + sampling, the kernel forbids cpu=-1 for mmap. We open
            // one event per CPU in the process's affinity mask. Using affinity
            // rather than all online CPUs avoids opening fds for CPUs the process
            // can never run on, reducing inherited-context overhead on thread
            // create/exit (see https://github.com/dial9-rs/dial9/issues/579).
            let cpus = get_affinity_cpus()?;
            events.reserve(cpus.len());
            for &cpu in &cpus {
                events.push(open_perf_event(&mut attr, pid, cpu, page_count, true)?);
            }
        }

        Ok(PerfSamplerImpl {
            events,
            parse_config: ParseConfig::from(attr),
            attr,
            include_kernel: config.include_kernel,
            recover_leaf_callers: recover_leaf_callers(config),
            max_tracked_threads: config.max_tracked_threads,
            page_count,
            lost: 0,
            paused: AtomicBool::new(false),
        })
    }

    pub(super) fn new_per_thread(config: &SamplerConfig) -> io::Result<Self> {
        let mut attr = Self::build_attr(config)?;
        let page_count = ring_page_count(config.ring_buffer_bytes, page_size())?;

        // Probe perf_event_open to detect if it's blocked (e.g., seccomp on
        // ECS/Fargate). Without this, creation succeeds but every subsequent
        // track_current_thread() call fails silently.
        let probe_fd = unsafe {
            perf_event_open_sys::perf_event_open(
                &mut attr,
                0,  // current thread
                -1, // any CPU
                -1, // no group
                PERF_FLAG_FD_CLOEXEC as libc::c_ulong,
            )
        };
        if probe_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { libc::close(probe_fd) };

        Ok(PerfSamplerImpl {
            events: Vec::new(),
            parse_config: ParseConfig::from(attr),
            attr,
            include_kernel: config.include_kernel,
            recover_leaf_callers: recover_leaf_callers(config),
            max_tracked_threads: config.max_tracked_threads,
            page_count,
            lost: 0,
            paused: AtomicBool::new(false),
        })
    }

    fn build_attr(config: &SamplerConfig) -> io::Result<perf_event_attr> {
        use crate::SamplingMode;

        match config.sampling {
            SamplingMode::FrequencyHz(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "FrequencyHz(0) is invalid",
                ));
            }
            SamplingMode::FrequencyHz(hz) => {
                // Check max sample rate
                if let Ok(contents) =
                    std::fs::read_to_string("/proc/sys/kernel/perf_event_max_sample_rate")
                    && let Ok(max_rate) = contents.trim().parse::<u64>()
                    && hz > max_rate
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "requested frequency {} exceeds kernel max {} \
                             (see /proc/sys/kernel/perf_event_max_sample_rate)",
                            hz, max_rate
                        ),
                    ));
                }
            }
            SamplingMode::Period(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Period must be >= 1",
                ));
            }
            SamplingMode::Period(_) => {}
        }

        let mut attr = perf_event_attr::default();
        attr.size = std::mem::size_of::<perf_event_attr>() as u32;

        match config.event_source {
            EventSource::HwCpuCycles => {
                attr.type_ = PERF_TYPE_HARDWARE;
                attr.config = PERF_COUNT_HW_CPU_CYCLES as u64;
            }
            EventSource::SwCpuClock => {
                attr.type_ = PERF_TYPE_SOFTWARE;
                attr.config = PERF_COUNT_SW_CPU_CLOCK as u64;
            }
            EventSource::SwTaskClock => {
                attr.type_ = PERF_TYPE_SOFTWARE;
                attr.config = PERF_COUNT_SW_TASK_CLOCK as u64;
            }
            EventSource::SwContextSwitches => {
                attr.type_ = PERF_TYPE_SOFTWARE;
                attr.config = PERF_COUNT_SW_CONTEXT_SWITCHES as u64;
            }
            EventSource::Tracepoint(id) => {
                attr.type_ = PERF_TYPE_TRACEPOINT;
                attr.config = id as u64;
            }
        }

        let is_event_based = matches!(
            config.event_source,
            EventSource::SwContextSwitches | EventSource::Tracepoint(_)
        );

        attr.sample_type = PERF_SAMPLE_IP as u64
            | PERF_SAMPLE_CALLCHAIN as u64
            | PERF_SAMPLE_TID as u64
            | PERF_SAMPLE_TIME as u64
            | PERF_SAMPLE_CPU as u64
            // Omit PERF_SAMPLE_PERIOD in Period mode. When set, perf_swevent_event()
            // emits a sample on every SW event, skipping the countdown
            // that implements 1-in-N sampling.
            | if matches!(config.sampling, SamplingMode::FrequencyHz(_)) {
                PERF_SAMPLE_PERIOD as u64
            } else {
                0
            }
            // PERF_SAMPLE_RAW includes the tracepoint's raw event data (field
            // values) in each sample. Only tracepoints produce meaningful raw
            // data; CPU and context-switch sources have nothing to attach.
            | if matches!(config.event_source, EventSource::Tracepoint(_)) {
                PERF_SAMPLE_RAW as u64
            } else {
                0
            }
            // aarch64: the kernel's callchain walks the x29 chain only, so a
            // frameless leaf loses its immediate caller. When asked to, record
            // x30 (LR), one extra u64 per sample, and re-insert the frame in
            // `insert_leaf_caller`.
            | if recover_leaf_callers(config) {
                PERF_SAMPLE_REGS_USER as u64
            } else {
                0
            };

        #[cfg(target_arch = "aarch64")]
        if recover_leaf_callers(config) {
            attr.sample_regs_user = 1u64 << PERF_REG_ARM64_LR;
        }

        // Stamp samples with CLOCK_MONOTONIC so they share a clock with ctimer
        // samples and `telemetry::events::clock_monotonic_ns()`.
        attr.set_use_clockid(1);
        attr.clockid = libc::CLOCK_MONOTONIC;

        attr.set_disabled(1);
        match config.sampling {
            SamplingMode::Period(period) => {
                // exclude_kernel must remain 0 since context switches fire in
                // kernel context; kernel callchain frames are filtered at
                // parse time via USER_ADDR_LIMIT.
                attr.sample_period = period;
                // Leave `wakeup_events` at 0: it only trades a poll/epoll
                // wakeup for the reader, and nothing here polls the fd --
                // samples are drained by checking the ring. Setting it to
                // 1 queues a deferred wakeup in the kernel on every sample
                // (every context switch, for the sched profiler) for no
                // benefit.
                attr.set_sample_id_all(1);
            }
            SamplingMode::FrequencyHz(hz) => {
                attr.sample_freq = hz;
                attr.set_freq(1);
                attr.set_sample_id_all(1);
                if !is_event_based {
                    attr.set_inherit(1);
                }
                if excludes_kernel(config) {
                    attr.set_exclude_kernel(1);
                    attr.set_exclude_hv(1);
                    attr.set_exclude_callchain_kernel(1);
                }
            }
        }

        Ok(attr)
    }
}

/// Whether events opened for `config` exclude the kernel, which lets them open
/// under `perf_event_paranoid` 2.
pub(super) fn excludes_kernel(config: &SamplerConfig) -> bool {
    matches!(config.sampling, crate::SamplingMode::FrequencyHz(_))
        && !matches!(
            config.event_source,
            EventSource::SwContextSwitches | EventSource::Tracepoint(_)
        )
        && !config.include_kernel
}

impl super::sampler::SamplerBackend for PerfSamplerImpl {
    fn active_backend(&self) -> crate::sampler::ActiveCpuBackend {
        crate::sampler::ActiveCpuBackend::Perf
    }

    // Per-thread mode: call from the thread you want to monitor.
    // This opens an event fd scoped to the calling tid with cpu=-1.
    fn track_current_thread(&mut self) -> io::Result<()> {
        if self.events.len() >= self.max_tracked_threads {
            return Err(io::Error::other(format!(
                "perf sampler: max tracked threads ({}) reached, \
                 refusing to open another fd",
                self.max_tracked_threads
            )));
        }
        let enable = !self.paused.load(Ordering::Relaxed);
        let mut ev = open_perf_event(&mut self.attr, 0, -1, self.page_count, enable)?;
        // open_perf_event stores tid=0 (the "current thread" sentinel passed to
        // perf_event_open). Resolve to the real tid so stop_tracking_current_thread
        // can find this event later.
        ev.tid = gettid() as i32;
        self.events.push(ev);
        Ok(())
    }

    /// Must be called from the same thread that called track_current_thread.
    /// Dropping the event closes fd and unmaps ring, unread samples are lost.
    fn stop_tracking_current_thread(&mut self) {
        let tid = gettid() as i32;
        if let Some(idx) = self.events.iter().position(|ev| ev.tid == tid) {
            self.events.swap_remove(idx);
        }
    }

    fn has_pending(&self) -> bool {
        self.events.iter().any(|ev| ev.ring.has_data())
    }

    /// Non-blocking drain of all currently available records.
    fn for_each_sample(&mut self, f: &mut dyn FnMut(&Sample)) {
        let parse_config = self.parse_config.clone();

        for ev in &mut self.events {
            ev.ring.for_each_record(|record| {
                let mut buf = Vec::with_capacity(record.header.size as usize);
                let header_bytes: [u8; 8] = unsafe { std::mem::transmute(record.header) };
                buf.extend_from_slice(&header_bytes);
                match &record.body {
                    super::ring_buffer::RecordBody::Contiguous(data) => buf.extend_from_slice(data),
                    super::ring_buffer::RecordBody::Split(a, b) => {
                        buf.extend_from_slice(a);
                        buf.extend_from_slice(b);
                    }
                }

                let mut parser = Parser::new(buf.as_slice(), parse_config.clone());
                let parsed = match parser.parse::<Record>() {
                    Ok(r) => r,
                    Err(_) => return,
                };

                let sample = match parsed {
                    Record::Sample(s) => {
                        let include_kernel = self.include_kernel;
                        let (mut callchain, user_pc) =
                            filter_callchain(s.callchain().unwrap_or(&[]), include_kernel);
                        if self.recover_leaf_callers {
                            recover_leaf_caller(&mut callchain, user_pc, &s);
                        }
                        Sample {
                            ip: s.ip().unwrap_or(0),
                            pid: s.pid().unwrap_or(0),
                            tid: s.tid().unwrap_or(0),
                            time: s.time().unwrap_or(0),
                            cpu: s.cpu(),
                            period: s.period().unwrap_or(0),
                            callchain,
                            raw: s.raw().map(|r| r.to_vec()),
                        }
                    }
                    Record::Lost(lost) => {
                        // Ring buffer overflow; surfaced through `take_lost`.
                        tracing::debug!("[perf] lost {} events (ring buffer overflow)", lost.lost);
                        self.lost = self.lost.saturating_add(lost.lost);
                        return;
                    }
                    _ => return,
                };

                f(&sample);
            });
        }
    }

    fn drain_samples(&mut self) -> Vec<Sample> {
        let mut samples = Vec::new();
        self.for_each_sample(&mut |s| samples.push(s.clone()));
        samples
    }

    fn take_lost(&mut self) -> u64 {
        std::mem::take(&mut self.lost)
    }

    /// Pause collection. Ring buffers remain mapped and pending samples can
    /// still be drained. Reversible via `enable`.
    ///
    /// A failed ioctl leaves that event sampling, so it is logged: this is
    /// what a recorder's `disable()` relies on to stop CPU profiling.
    fn disable(&self) {
        self.paused.store(true, Ordering::Relaxed);
        for ev in &self.events {
            // SAFETY: `ev.fd` is a perf event fd this sampler opened and still owns.
            if unsafe { perf_event_open_sys::ioctls::DISABLE(ev.fd, 0) } < 0 {
                let err = io::Error::last_os_error();
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!(
                        fd = ev.fd,
                        "perf: PERF_EVENT_IOC_DISABLE failed, the event keeps sampling: {err}"
                    );
                });
            }
        }
    }

    /// Resume collection after disable().
    fn enable(&self) {
        self.paused.store(false, Ordering::Relaxed);
        for ev in &self.events {
            // SAFETY: `ev.fd` is a perf event fd this sampler opened and still owns.
            if unsafe { perf_event_open_sys::ioctls::ENABLE(ev.fd, 0) } < 0 {
                let err = io::Error::last_os_error();
                rate_limited!(Duration::from_secs(60), {
                    tracing::warn!(
                        fd = ev.fd,
                        "perf: PERF_EVENT_IOC_ENABLE failed, the event stays paused: {err}"
                    );
                });
            }
        }
    }
}

/// `PERF_REG_ARM64_LR` from `arch/arm64/include/uapi/asm/perf_regs.h`: x30.
#[cfg(target_arch = "aarch64")]
const PERF_REG_ARM64_LR: u32 = 30;

/// Link register from a sample's recorded user registers. `Registers::regs`
/// holds only the requested registers in ascending mask-bit order, so the
/// index is the count of set mask bits below LR.
///
/// PAC is stripped here: the kernel strips it from the addresses it puts in the
/// callchain but not from `PERF_SAMPLE_REGS_USER`. Stripping is what lets a
/// signed caller be recovered at all — left signed it resolves outside the text
/// and the frame is dropped.
#[cfg(target_arch = "aarch64")]
fn lr_from_regs(regs: &perf_event_data::Registers<'_>) -> Option<u64> {
    let bit = 1u64 << PERF_REG_ARM64_LR;
    if regs.mask & bit == 0 {
        return None;
    }
    let idx = (regs.mask & (bit - 1)).count_ones() as usize;
    let lr = *regs.regs.get(idx)?;
    Some(crate::sys::fp_profiler::unwind::strip_pac(lr as usize) as u64)
}

/// Whether this sampler repairs frameless leaves: asked for, and on the only
/// architecture whose kernel walk drops the frame.
fn recover_leaf_callers(config: &SamplerConfig) -> bool {
    cfg!(target_arch = "aarch64") && config.recover_leaf_callers
}

/// Repair the chain's dropped leaf-caller frame, where the platform can.
///
/// Only the aarch64 walks lose that frame, so this is a no-op elsewhere; the
/// `cfg` lives here rather than at the call site so the drain reads straight
/// through.
#[cfg(target_arch = "aarch64")]
fn recover_leaf_caller(chain: &mut Vec<u64>, user_pc: usize, s: &perf_event_data::Sample<'_>) {
    if let Some(lr) = s.regs_user().and_then(lr_from_regs) {
        insert_leaf_caller(chain, user_pc, lr, s.pid());
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn recover_leaf_caller(_chain: &mut Vec<u64>, _user_pc: usize, _s: &perf_event_data::Sample<'_>) {}

/// Re-insert the immediate caller the kernel's x29-chain walk dropped.
///
/// `chain` is already filtered by [`filter_callchain`], so its entries are call
/// sites and `lr` is converted to one before comparing. The recovered frame
/// belongs next to the sampled *user* PC: with `include_kernel` the chain
/// starts with kernel frames, and `user_pc` is the index of the first user
/// entry rather than 0. The decision is
/// [`crate::sys::func_starts::lr_is_missing_caller`], shared with the ctimer
/// backend's walk.
///
/// The table describes `/proc/self/maps`, so it applies only to this process's
/// samples. `start_for_pid` and `inherit` can deliver samples from others,
/// whose addresses would be judged against our symbol boundaries and could
/// resolve to one of our functions. A foreign sample gets no table and takes
/// the same path as a missing one: the chain is left alone.
///
/// Drain is caller context, so the table is built on demand — a perf-only
/// process never pays for it at startup, and a foreign sample never builds it.
#[cfg(target_arch = "aarch64")]
fn insert_leaf_caller(chain: &mut Vec<u64>, user_pc: usize, lr: u64, sample_pid: Option<u32>) {
    let table =
        (sample_pid == Some(std::process::id())).then(crate::sys::func_starts::get_or_build);
    insert_leaf_caller_with(chain, user_pc, lr, table);
}

/// [`insert_leaf_caller`] with the table supplied, so it can be tested without
/// one built from this process.
#[cfg(target_arch = "aarch64")]
fn insert_leaf_caller_with(
    chain: &mut Vec<u64>,
    user_pc: usize,
    lr: u64,
    table: Option<&crate::sys::func_starts::FuncStarts>,
) {
    let Some(&pc) = chain.get(user_pc) else {
        return;
    };
    if lr == 0 {
        return;
    }
    let site = call_site_addr(lr);
    let chain_site = chain.get(user_pc + 1).copied();
    if crate::sys::func_starts::lr_is_missing_caller(pc, site, chain_site, table) {
        chain.insert(user_pc + 1, site);
    }
}

/// Filter a raw perf callchain, removing zero addresses, perf context markers
/// (PERF_CONTEXT_KERNEL, PERF_CONTEXT_USER, etc.), and optionally kernel addresses.
/// User return addresses become call-site addresses.
/// Returns the filtered chain and the index of the sampled user PC within it,
/// which is 0 unless kernel frames were kept ahead of it.
fn filter_callchain(raw: &[u64], include_kernel: bool) -> (Vec<u64>, usize) {
    let sampled_pc = raw
        .iter()
        .position(|&a| a == PERF_CONTEXT_USER)
        .map_or(0, |marker| marker + 1);
    let mut out = Vec::with_capacity(raw.len());
    let mut user_pc = 0;
    for (i, &a) in raw.iter().enumerate() {
        let addr = if i == sampled_pc || a >= USER_ADDR_LIMIT {
            a
        } else {
            call_site_addr(a)
        };
        if addr == 0
            || addr >= PERF_CONTEXT_START_MARKER
            || (!include_kernel && addr >= USER_ADDR_LIMIT)
        {
            continue;
        }
        if i == sampled_pc {
            user_pc = out.len();
        }
        out.push(addr);
    }
    (out, user_pc)
}

/// Get the CPUs in this process's effective affinity mask from /proc/self/status Cpus_allowed_list.
/// Format is like "0-7" or "0-3,5,7-11".
fn get_affinity_cpus() -> io::Result<Vec<i32>> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    for line in status.lines() {
        if let Some(list) = line.strip_prefix("Cpus_allowed_list:\t") {
            return parse_cpu_list(list.trim());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Cpus_allowed_list not found in /proc/self/status",
    ))
}

/// Parse a CPU list string like "0-7" or "0-3,5,7-11" into a sorted Vec of CPU indices.
fn parse_cpu_list(s: &str) -> io::Result<Vec<i32>> {
    let mut cpus = Vec::new();
    for part in s.split(',') {
        if let Some((start, end)) = part.split_once('-') {
            let start: i32 = start.parse().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad cpu range: {e}"))
            })?;
            let end: i32 = end.parse().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad cpu range: {e}"))
            })?;
            cpus.extend(start..=end);
        } else {
            let cpu: i32 = part.parse().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad cpu id: {e}"))
            })?;
            cpus.push(cpu);
        }
    }
    Ok(cpus)
}

#[cfg(all(test, target_arch = "aarch64"))]
mod lr_regs_tests {
    use super::*;
    use std::borrow::Cow;

    fn regs(mask: u64, values: &[u64]) -> perf_event_data::Registers<'static> {
        perf_event_data::Registers {
            abi: perf_event_data::SampleRegsAbi::ABI_64,
            mask,
            regs: Cow::Owned(values.to_vec()),
        }
    }

    /// The kernel does not strip PAC from `PERF_SAMPLE_REGS_USER`, so a signed
    /// LR arrives here with bits set above the address. Left in place it passes
    /// every bound check and names a bogus function.
    #[test]
    fn strips_pac_from_lr() {
        let signed = 0x00aa_0000_0040_2020u64;
        let lr = lr_from_regs(&regs(1 << PERF_REG_ARM64_LR, &[signed]));
        assert_eq!(lr, Some(0x0000_0000_0040_2020));
    }

    /// Only requested registers are present, so the index is the number of set
    /// mask bits below LR, not the register number.
    #[test]
    fn indexes_lr_by_mask_position() {
        let mask = (1 << 0) | (1 << 29) | (1 << PERF_REG_ARM64_LR);
        let lr = lr_from_regs(&regs(mask, &[0x11, 0x22, 0x40_2020]));
        assert_eq!(lr, Some(0x40_2020));
    }

    #[test]
    fn absent_lr_is_none() {
        assert_eq!(lr_from_regs(&regs(1 << 29, &[0x22])), None);
        // Mask claims LR but the payload is short.
        assert_eq!(lr_from_regs(&regs(1 << PERF_REG_ARM64_LR, &[])), None);
    }
}

/// `filter_callchain`'s user-PC index, and `insert_leaf_caller` using it. The
/// index is 0 only when kernel frames were filtered out; with `include_kernel`
/// the rule has to be applied further in, or every such sample silently keeps
/// the dropped frame.
#[cfg(all(test, target_arch = "aarch64"))]
mod user_pc_tests {
    use super::*;
    use crate::sys::func_starts::FuncStarts;

    const LEAF: u64 = 0x40_1000;
    const CALLER: u64 = 0x40_2000;
    const GRANDPARENT: u64 = 0x40_3000;
    const TEXT_END: u64 = 0x40_4000;

    fn table() -> FuncStarts {
        FuncStarts::from_sorted_for_test(vec![LEAF, CALLER, GRANDPARENT], TEXT_END)
    }

    #[test]
    fn user_pc_is_zero_without_kernel_frames() {
        let raw = [PERF_CONTEXT_USER, LEAF + 0x10, GRANDPARENT + 0x30];
        let (chain, user_pc) = filter_callchain(&raw, false);
        assert_eq!(user_pc, 0);
        assert_eq!(chain, vec![LEAF + 0x10, GRANDPARENT + 0x30 - 1]);
    }

    #[test]
    fn user_pc_skips_kept_kernel_frames() {
        let k = USER_ADDR_LIMIT + 0x100;
        // Any value at or above the marker base is a context marker and is
        // filtered out; only PERF_CONTEXT_USER is needed to locate the user PC.
        let raw = [
            PERF_CONTEXT_START_MARKER,
            k,
            k + 4,
            PERF_CONTEXT_USER,
            LEAF + 0x10,
            GRANDPARENT + 0x30,
        ];
        let (chain, user_pc) = filter_callchain(&raw, true);
        assert_eq!(user_pc, 2);
        assert_eq!(chain[user_pc], LEAF + 0x10);
    }

    #[test]
    fn inserts_at_the_user_pc_not_index_zero() {
        let k = USER_ADDR_LIMIT + 0x100;
        let mut chain = vec![k, k + 4, LEAF + 0x10, GRANDPARENT + 0x30];
        insert_leaf_caller_with(&mut chain, 2, CALLER + 0x20, Some(&table()));
        assert_eq!(
            chain,
            vec![k, k + 4, LEAF + 0x10, CALLER + 0x20 - 1, GRANDPARENT + 0x30]
        );
    }

    #[inline(never)]
    extern "C" fn gate_callee(x: u64) -> u64 {
        std::hint::black_box(x).wrapping_add(1)
    }

    #[inline(never)]
    extern "C" fn gate_caller(x: u64) -> u64 {
        gate_callee(x).wrapping_add(2)
    }

    /// A sample from another process must be left alone, and one from this
    /// process must be repaired.
    ///
    /// Real function addresses, not synthetic ones: the table is built from
    /// this process's own `/proc/self/maps`, so made-up addresses resolve to
    /// nothing and the gate's two branches would behave identically.
    #[test]
    fn the_pid_gate_decides_whether_a_sample_is_repaired() {
        let pc = gate_callee as *const () as u64 + 4;
        let lr = gate_caller as *const () as u64 + 8;
        let outer = gate_caller as *const () as u64 + 16;
        let chain = vec![pc, outer];

        // Our own pid: the caller derived from LR is inserted.
        let mut ours = chain.clone();
        insert_leaf_caller(&mut ours, 0, lr, Some(std::process::id()));
        assert_eq!(
            ours,
            vec![pc, call_site_addr(lr), outer],
            "a sample from this process must have its caller restored"
        );

        // Another pid, or none: the table says nothing about those addresses.
        for pid in [Some(std::process::id().wrapping_add(1)), None] {
            let mut other = chain.clone();
            insert_leaf_caller(&mut other, 0, lr, pid);
            assert_eq!(other, chain, "pid {pid:?} must be left alone");
        }
    }

    /// The chain already reports the caller, so inserting would duplicate it.
    /// This is the comparison that needs `lr` in call-site form.
    #[test]
    fn skips_when_the_chain_already_has_the_call_site() {
        let site = call_site_addr(CALLER + 0x20);
        let mut chain = vec![LEAF + 0x10, site];
        let before = chain.clone();
        insert_leaf_caller_with(&mut chain, 0, CALLER + 0x20, Some(&table()));
        assert_eq!(chain, before);
    }

    #[test]
    fn handles_a_chain_that_ends_at_the_pc() {
        let mut chain = vec![LEAF + 0x10];
        insert_leaf_caller_with(&mut chain, 0, CALLER + 0x20, Some(&table()));
        assert_eq!(chain, vec![LEAF + 0x10, CALLER + 0x20 - 1]);
    }

    #[test]
    fn does_nothing_for_an_out_of_range_user_pc() {
        let mut chain = vec![LEAF + 0x10];
        insert_leaf_caller_with(&mut chain, 5, CALLER + 0x20, Some(&table()));
        assert_eq!(chain, vec![LEAF + 0x10]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::SamplingMode;
    use rstest::rstest;

    #[test]
    fn filter_callchain_removes_zeros_and_context_markers() {
        let raw = [PERF_CONTEXT_USER, 0x1000, 0, 0x2001, 0];
        let (result, _) = filter_callchain(&raw, false);
        assert_eq!(result, vec![0x1000, 0x2000]);
    }

    #[test]
    fn filter_callchain_excludes_kernel_addrs_when_not_included() {
        let kernel_addr = USER_ADDR_LIMIT + 0x1000;
        let user_addr = 0x5555_0000_1000u64;
        let raw = [user_addr, kernel_addr];
        assert_eq!(filter_callchain(&raw, false).0, vec![user_addr]);
    }

    #[test]
    fn filter_callchain_includes_kernel_addrs_when_included() {
        let kernel_addr = USER_ADDR_LIMIT + 0x1000;
        let user_addr = 0x5555_0000_1000u64;
        let raw = [user_addr, kernel_addr];
        assert_eq!(filter_callchain(&raw, true).0, vec![user_addr, kernel_addr]);
    }

    #[test]
    fn filter_callchain_adjusts_user_return_addrs_but_not_the_sampled_pc() {
        let (pc, ret) = (0x5555_0000_1000u64, 0x5555_0000_2000u64);
        let raw = [PERF_CONTEXT_USER, pc, ret];
        assert_eq!(filter_callchain(&raw, false).0, vec![pc, ret - 1]);
    }

    #[test]
    fn filter_callchain_rejects_all_context_markers() {
        let markers = [
            PERF_CONTEXT_START_MARKER,
            PERF_CONTEXT_START_MARKER + 1,
            u64::MAX,
            u64::MAX - 128,
        ];
        assert!(filter_callchain(&markers, true).0.is_empty());
    }

    /// Period mode must not ask the kernel to wake a poll reader per
    /// sample: nothing polls these fds (draining checks the ring), so
    /// `wakeup_events = 1` only queued a deferred wakeup on every sched
    /// event. Regression test for dial9#1210.
    #[test]
    fn period_mode_does_not_request_a_wakeup_per_sample() {
        let config = SamplerConfig::default()
            .event_source(EventSource::SwContextSwitches)
            .sampling(crate::SamplingMode::Period(1));
        let attr = PerfSamplerImpl::build_attr(&config).expect("build attr");
        assert_eq!(attr.sample_period, 1);
        assert_eq!(attr.wakeup_events, 0);
    }

    /// User-only events must also exclude kernel callchains. Since Linux a4573a3838ae,
    /// `perf_event_open` checks kernel profiling privilege for a kernel callchain even with
    /// `exclude_kernel` set, so these events would fail under `perf_event_paranoid` 2.
    #[rstest]
    #[case::cpu_clock(EventSource::SwCpuClock, SamplingMode::FrequencyHz(99), false, true)]
    #[case::task_clock(EventSource::SwTaskClock, SamplingMode::FrequencyHz(99), false, true)]
    #[case::hw_cycles(EventSource::HwCpuCycles, SamplingMode::FrequencyHz(99), false, true)]
    #[case::cpu_kernel(EventSource::SwCpuClock, SamplingMode::FrequencyHz(99), true, false)]
    #[case::ctxsw(EventSource::SwContextSwitches, SamplingMode::Period(1), false, false)]
    #[case::tracepoint(EventSource::Tracepoint(0), SamplingMode::Period(1), false, false)]
    fn user_only_events_exclude_kernel_callchains(
        #[case] source: EventSource,
        #[case] sampling: SamplingMode,
        #[case] include_kernel: bool,
        #[case] user_only: bool,
    ) {
        let config = SamplerConfig::default()
            .event_source(source)
            .sampling(sampling)
            .include_kernel(include_kernel);
        assert_eq!(excludes_kernel(&config), user_only);
        let attr = PerfSamplerImpl::build_attr(&config).expect("build attr");
        assert_ne!(attr.sample_type & PERF_SAMPLE_CALLCHAIN as u64, 0);
        let user_only = u64::from(user_only);
        assert_eq!(attr.exclude_kernel(), user_only);
        assert_eq!(attr.exclude_hv(), user_only);
        assert_eq!(attr.exclude_callchain_kernel(), user_only);
    }

    #[test]
    fn ring_page_count_defaults_and_rounds_up_to_power_of_two_pages() {
        let default = crate::sampler::DEFAULT_RING_BUFFER_BYTES;
        assert_eq!(ring_page_count(default, 4096).unwrap(), 128);
        assert_eq!(ring_page_count(default, 65536).unwrap(), 8);
        let pages = |bytes| ring_page_count(NonZeroUsize::new(bytes).unwrap(), 4096).unwrap();
        assert_eq!(pages(1), 1);
        assert_eq!(pages(4096), 1);
        assert_eq!(pages(4097), 2);
        assert_eq!(pages(3 * 4096), 4);
    }

    #[test]
    fn ring_page_count_rejects_sizes_that_overflow() {
        for bytes in [usize::MAX, usize::MAX - 4096] {
            let err = ring_page_count(NonZeroUsize::new(bytes).unwrap(), 4096).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn mlock_budget_error_names_both_limits() {
        let msg = RingMlockBudgetError {
            mmap_bytes: 516 * 1024,
            mlock_kb: Some(516),
            memlock: Some(8 * 1024 * 1024),
        }
        .to_string();
        assert!(msg.contains("516 KiB perf ring buffer"), "{msg}");
        assert!(
            msg.contains("kernel.perf_event_mlock_kb (516 KiB)"),
            "{msg}"
        );
        assert!(msg.contains("RLIMIT_MEMLOCK (8192 KiB)"), "{msg}");
        assert!(msg.contains("perf_event_open itself succeeded"), "{msg}");

        let msg = RingMlockBudgetError {
            mmap_bytes: 4096,
            mlock_kb: None,
            memlock: Some(libc::RLIM_INFINITY),
        }
        .to_string();
        assert!(msg.contains("kernel.perf_event_mlock_kb per CPU"), "{msg}");
        assert!(msg.contains("RLIMIT_MEMLOCK (unlimited)"), "{msg}");

        let err = io::Error::new(
            io::ErrorKind::PermissionDenied,
            RingMlockBudgetError::for_mmap(0),
        );
        assert!(
            crate::sys::linux::sampler::is_perf_blocked(&err),
            "an over-budget ring must still fall back to ctimer"
        );
    }

    #[test]
    fn ring_over_the_mlock_budget_names_the_limits() {
        // `perf_event_mlock_kb` per online CPU plus `RLIMIT_MEMLOCK`. Online
        // CPUs as the kernel counts them, not this process's affinity.
        // SAFETY: `sysconf` reads no caller memory.
        let online_cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        let online_cpus = u64::try_from(online_cpus).expect("online CPU count");
        let limits = RingMlockBudgetError::for_mmap(0);
        let (Some(mlock_kb), Some(memlock)) = (limits.mlock_kb, limits.memlock) else {
            eprintln!("skipping: perf mlock limits unreadable");
            return;
        };
        // `rlim_t` is 32 bits wide on some targets.
        #[allow(clippy::unnecessary_cast)]
        let budget = (mlock_kb * 1024)
            .saturating_mul(online_cpus)
            .saturating_add(memlock as u64);
        // One ring larger than the whole budget fails on its own, without
        // first using up the budget other perf users of this uid share.
        let ring_bytes = budget.saturating_add(1);
        if ring_bytes > 256 << 20 {
            eprintln!("skipping: mlock budget of {budget} bytes is too large to exceed");
            return;
        }
        let config = SamplerConfig::default().ring_buffer_size(
            usize::try_from(ring_bytes)
                .ok()
                .and_then(NonZeroUsize::new)
                .expect("ring size fits usize"),
        );

        let err = match PerfSamplerImpl::start_for_pid(0, &config) {
            // root, CAP_IPC_LOCK and perf_event_paranoid=-1 are exempt.
            Ok(_) => {
                eprintln!("skipping: this process is exempt from the perf mlock budget");
                return;
            }
            Err(e) if e.raw_os_error().is_some() => {
                eprintln!("skipping: perf_event_open unavailable: {e}");
                return;
            }
            Err(e) => e,
        };

        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        let msg = err.to_string();
        assert!(msg.contains("perf_event_mlock_kb"), "{msg}");
        assert!(msg.contains("RLIMIT_MEMLOCK"), "{msg}");
    }

    #[test]
    fn parse_cpu_list_single() {
        assert_eq!(parse_cpu_list("0").unwrap(), vec![0]);
        assert_eq!(parse_cpu_list("5").unwrap(), vec![5]);
    }

    #[test]
    fn parse_cpu_list_range() {
        assert_eq!(parse_cpu_list("0-3").unwrap(), vec![0, 1, 2, 3]);
    }

    #[test]
    fn parse_cpu_list_mixed() {
        assert_eq!(
            parse_cpu_list("0-3,5,7-9").unwrap(),
            vec![0, 1, 2, 3, 5, 7, 8, 9]
        );
    }

    #[test]
    fn get_affinity_cpus_returns_valid_set() {
        let affinity = get_affinity_cpus().expect("should read affinity");
        assert!(
            !affinity.is_empty(),
            "affinity should have at least one CPU"
        );
        assert!(affinity.iter().all(|&c| c >= 0));
        for w in affinity.windows(2) {
            assert!(
                w[0] < w[1],
                "expected sorted unique CPUs, got {:?}",
                affinity
            );
        }
    }
}
