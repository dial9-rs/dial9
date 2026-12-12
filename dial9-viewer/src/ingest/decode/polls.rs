//! Poll reconstruction and sample-to-poll attribution.
//!
//! The module owns worker/tid correlation, open-poll recovery, binary-search
//! indices, and per-poll sample counts behind one interface. All internal poll
//! timestamps remain monotonic until [`PollTimeline::resolved`] creates the
//! public Parquet-facing rows.

use std::rc::Rc;

use rustc_hash::FxHashMap;

use super::attribution::AttributionInterval;
use super::clock::{ClockOffset, MonoNs};
use super::events::{PollEnd, PollStart, TaskSpawn, TaskTerminate, WakeEvent, WorkerPark};
use super::types::SchedulingDelayKind;
use super::{ResolvedPoll, TraceEvent};

/// Readiness evidence: when a task became runnable and how we know.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadyEvidence {
    pub(crate) timestamp: MonoNs,
    pub(crate) kind: SchedulingDelayKind,
    pub(crate) waker_task_id: Option<u64>,
}

/// One reconstructed poll in the producer's monotonic clock domain.
#[derive(Debug, Clone)]
pub(crate) struct PollRecord {
    pub(crate) start: MonoNs,
    pub(crate) end: MonoNs,
    pub(crate) worker_id: u64,
    pub(crate) task_id: u64,
    pub(crate) spawn_loc: Option<Rc<str>>,
    /// Direct scheduled-to-poll measurement from Tokio's `TaskMeta`.
    pub(crate) scheduling_delay_ns: Option<u64>,
    /// Readiness evidence for this poll, when the segment could prove it.
    pub(crate) readiness: Option<ReadyEvidence>,
    /// Whether the polled task used dial9's traced waker. `None` when the source
    /// trace predates the `instrumented` field.
    pub(crate) task_instrumented: Option<bool>,
}

/// The span of a file in which every worker's event stream is present.
///
/// A file sealed incomplete (`segment.complete=false`) leaves each thread's
/// still-buffered events to the next file, and holds events the previous file
/// left behind, so near its edges some workers' streams have stopped (or not
/// yet started) while others run on. Outside this span a wake, a spawn or a
/// poll can be missing, so pairing a poll with the readiness that precedes it
/// can pick up evidence that belongs to a poll in another file. The viewer UI
/// derives the same span (`deriveCompleteWindow` in `ui/trace_parser.js`).
///
/// The end is the earliest last event of any worker: an idle worker cannot be
/// told from one whose events went to the next file, so it can be tighter than
/// needed, never looser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompleteWindow {
    /// The latest first event of any worker, or the file's open when earlier.
    pub(crate) start: MonoNs,
    /// The earliest last event of any worker. Before `start` when no instant
    /// has every worker in view.
    pub(crate) end: MonoNs,
    /// Sorted ends of polls that started in an earlier file (a worker's
    /// leading PollEnd). Readiness at or before one may have landed inside
    /// that poll, so it cannot explain a poll after it.
    pub(crate) cut_poll_ends: Vec<MonoNs>,
}

impl CompleteWindow {
    /// Derive the window from the per-worker events (poll start/end, park,
    /// unpark). `None` when nothing bounds it.
    ///
    /// `ragged` is whether the file was sealed incomplete; then both edges are
    /// bounded. `opened` is the file's first clock sync, written as the segment
    /// opens. Every event after it is in this file or a later one, so it
    /// bounds the start even when a worker parked across the open has no
    /// early events.
    ///
    /// On any file, a worker whose first event is a PollEnd was mid-poll as
    /// the file starts, and that poll's start is in an earlier file. A wake
    /// before that PollEnd may have landed inside it, so pairings across it
    /// are dropped (`cut_poll_ends`); a complete file gets unbounded edges.
    ///
    /// `runtimes` holds the worker lists the writer named for its runtimes. A
    /// task is polled only by its runtime's workers, so a listed worker with no
    /// events here matters when another worker of its runtime is here: it may
    /// be a lightly loaded worker whose whole buffer went to the next file, so
    /// the window is empty. A runtime with no worker here is ignored, since the
    /// writer keeps a dropped runtime's entry.
    pub(crate) fn of(
        events: &[TraceEvent],
        opened: Option<MonoNs>,
        runtimes: &FxHashMap<String, Vec<u64>>,
        ragged: bool,
    ) -> Option<Self> {
        // worker -> (first, last, whether the first event is a PollEnd)
        let mut bounds: FxHashMap<u64, (MonoNs, MonoNs, bool)> = FxHashMap::default();
        for event in events {
            let (worker_id, timestamp, is_poll_end) = match event {
                TraceEvent::PollStart(e) => (e.worker_id, e.timestamp_ns, false),
                TraceEvent::PollEnd(e) => (e.worker_id, e.timestamp_ns, true),
                TraceEvent::WorkerPark(e) => (e.worker_id, e.timestamp_ns, false),
                TraceEvent::WorkerUnpark(e) => (e.worker_id, e.timestamp_ns, false),
                TraceEvent::TaskSpawn(_)
                | TraceEvent::TaskTerminate(_)
                | TraceEvent::Wake(_)
                | TraceEvent::CpuSample(_) => continue,
            };
            // BLOCKING=254 and UNKNOWN=255 are sentinels (e.g. a PollEnd on a
            // thread that gave its worker away), not a worker's stream.
            if worker_id >= 254 {
                continue;
            }
            let timestamp = MonoNs(timestamp);
            bounds
                .entry(worker_id)
                .and_modify(|(first, last, mid_poll)| {
                    if timestamp < *first {
                        *first = timestamp;
                        *mid_poll = is_poll_end;
                    } else if timestamp == *first {
                        *mid_poll |= is_poll_end;
                    }
                    *last = (*last).max(timestamp);
                })
                .or_insert((timestamp, timestamp, is_poll_end));
        }
        let mut cut_poll_ends: Vec<MonoNs> = bounds
            .values()
            .filter(|(_, _, mid_poll)| *mid_poll)
            .map(|(first, _, _)| *first)
            .collect();
        cut_poll_ends.sort_unstable();
        cut_poll_ends.dedup();
        if !ragged {
            return (!cut_poll_ends.is_empty()).then_some(Self {
                start: MonoNs(0),
                end: MonoNs(u64::MAX),
                cut_poll_ends,
            });
        }
        let latest_first = bounds.values().map(|(first, _, _)| *first).max()?;
        let unseen = runtimes.values().any(|ids| {
            let mut ids = ids.iter().filter(|worker| **worker < 254);
            ids.clone().any(|worker| bounds.contains_key(worker))
                && ids.any(|worker| !bounds.contains_key(worker))
        });
        let (start, end) = if unseen {
            (opened.unwrap_or(MonoNs(u64::MAX)), MonoNs(0))
        } else {
            let start = opened.map_or(latest_first, |opened| opened.min(latest_first));
            let end = bounds.values().map(|(_, last, _)| *last).min()?;
            (start, end)
        };
        Some(Self {
            start,
            end,
            cut_poll_ends,
        })
    }

    /// Whether readiness at `ready` explaining a poll starting at `poll_start`
    /// lies inside the window.
    fn contains(&self, ready: MonoNs, poll_start: MonoNs) -> bool {
        let cut = self.cut_poll_ends.partition_point(|end| *end < ready);
        ready >= self.start
            && poll_start <= self.end
            && self
                .cut_poll_ends
                .get(cut)
                .is_none_or(|end| *end >= poll_start)
    }
}

pub(crate) struct PollTimeline {
    tid_bindings: FxHashMap<u32, Vec<(MonoNs, u64)>>,
    tid_handoff_gaps: FxHashMap<u32, Vec<(MonoNs, MonoNs)>>,
    records: Vec<PollRecord>,
    by_worker: FxHashMap<u64, Vec<usize>>,
    sample_counts: Vec<(u32, u32)>,
    end_unproven: u64,
}

fn merge_intervals(intervals: &mut Vec<(MonoNs, MonoNs)>) {
    intervals.sort_unstable_by_key(|(start, _)| *start);
    let mut write = 0;
    for read in 0..intervals.len() {
        let (start, end) = intervals[read];
        if write > 0 && start <= intervals[write - 1].1 {
            intervals[write - 1].1 = intervals[write - 1].1.max(end);
        } else {
            intervals[write] = (start, end);
            write += 1;
        }
    }
    intervals.truncate(write);
}

/// Binary-search indices over reconstructed polls.
pub(crate) struct PollIndex<'a> {
    by_task: FxHashMap<u64, Vec<&'a PollRecord>>,
    by_worker: FxHashMap<u64, Vec<&'a PollRecord>>,
}

impl<'a> PollIndex<'a> {
    pub(crate) fn new(records: &'a [PollRecord]) -> Self {
        let mut by_task: FxHashMap<u64, Vec<&PollRecord>> = FxHashMap::default();
        let mut by_worker: FxHashMap<u64, Vec<&PollRecord>> = FxHashMap::default();
        for poll in records {
            if poll.task_id == 0 {
                continue;
            }
            by_task.entry(poll.task_id).or_default().push(poll);
            by_worker.entry(poll.worker_id).or_default().push(poll);
        }
        Self { by_task, by_worker }
    }

    /// Resolve the task running on `worker_id` at a half-open poll instant.
    pub(crate) fn task_at(&self, worker_id: u64, timestamp: MonoNs) -> Option<u64> {
        let polls = self.by_worker.get(&worker_id)?;
        let position = polls.partition_point(|poll| poll.start <= timestamp);
        let poll = polls.get(position.checked_sub(1)?)?;
        (timestamp < poll.end).then_some(poll.task_id)
    }

    /// Resolve an exit at a poll boundary to the poll that just ended.
    pub(crate) fn task_at_exit(&self, worker_id: u64, timestamp: MonoNs) -> Option<u64> {
        let polls = self.by_worker.get(&worker_id)?;
        let before = polls.partition_point(|poll| poll.start < timestamp);
        if let Some(poll) = before.checked_sub(1).and_then(|index| polls.get(index))
            && timestamp <= poll.end
        {
            return Some(poll.task_id);
        }
        self.task_at(worker_id, timestamp)
    }

    pub(crate) fn task_polls(&self, task_id: u64) -> Option<&[&'a PollRecord]> {
        self.by_task.get(&task_id).map(Vec::as_slice)
    }

    /// Intersect one lifecycle range with the task's polls, retaining workers.
    pub(crate) fn intersections(
        &self,
        task_id: u64,
        start: MonoNs,
        end: MonoNs,
    ) -> Vec<AttributionInterval> {
        let Some(polls) = self.task_polls(task_id) else {
            return Vec::new();
        };
        let first = polls.partition_point(|poll| poll.end <= start);
        polls[first..]
            .iter()
            .take_while(|poll| poll.start < end)
            .filter_map(|poll| {
                let overlap_start = poll.start.max(start);
                let overlap_end = poll.end.min(end);
                if overlap_end <= overlap_start {
                    return None;
                }
                Some(AttributionInterval {
                    start: overlap_start,
                    end: overlap_end,
                    worker_id: u32::try_from(poll.worker_id).ok()?,
                })
            })
            .collect()
    }
}

/// Per-task readiness bookkeeping used while reconstructing polls.
#[derive(Default)]
struct TaskState {
    ready: Option<ReadyEvidence>,
    instrumented: Option<bool>,
    polling: bool,
    terminated: bool,
    /// The last poll closed without its own PollEnd (a `block_in_place`
    /// handoff or a lost PollEnd), so it may still have been running: a wake
    /// before the next poll may have landed inside it.
    end_unknown: bool,
}

/// Why a poll span is being closed, which decides whether its `end` is
/// evidence or a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseReason {
    /// An explicit `PollEnd`: the only event that proves when a poll stopped.
    Explicit,
    /// A `WorkerPark`. The worker parks on its own thread straight after the
    /// poll yields, so the park bounds the poll even with its `PollEnd` lost
    /// (the `block_in_place` handoff case).
    Park,
    /// Nothing proves when the poll ended - a later `PollStart` on the same
    /// worker, the same task reappearing on another worker, or a `WorkerUnpark`
    /// showing the worker sat parked meanwhile. The interval between the
    /// `PollStart` and this event may be mostly or entirely unobserved, so no
    /// span is emitted: a guessed `end` reads downstream as a long off-CPU poll
    /// (0 CPU samples over a wide span) that never happened.
    Unproven,
}

/// A poll open on a worker while its `PollEnd` has not yet arrived.
struct OpenPoll {
    start: MonoNs,
    worker_id: u64,
    task_id: u64,
    spawn_loc: Option<Rc<str>>,
    scheduling_delay_ns: Option<u64>,
    readiness: Option<ReadyEvidence>,
    task_instrumented: Option<bool>,
    /// A wake seen while this poll was running, made effective at PollEnd.
    wake_during_poll: Option<ReadyEvidence>,
}

/// Reconstructs poll spans while consuming per-task readiness evidence. This is
/// intentionally segment-local: a wake or spawn in another source file cannot
/// be ordered reliably while files fold independently.
#[derive(Default)]
struct Reconstructor {
    open_by_worker: FxHashMap<u64, OpenPoll>,
    open_worker_by_task: FxHashMap<u64, u64>,
    tasks: FxHashMap<u64, TaskState>,
    records: Vec<PollRecord>,
    /// Polls dropped because nothing proved their end. Surfaced through
    /// [`DecodeStats`](super::types::DecodeStats) so the loss stays visible.
    end_unproven: u64,
}

impl Reconstructor {
    fn task_spawn(&mut self, event: &TaskSpawn) {
        self.tasks.insert(
            event.task_id,
            TaskState {
                ready: Some(ReadyEvidence {
                    timestamp: MonoNs(event.timestamp_ns),
                    kind: SchedulingDelayKind::Spawn,
                    waker_task_id: None,
                }),
                instrumented: event.instrumented,
                polling: false,
                terminated: false,
                end_unknown: false,
            },
        );
    }

    fn task_terminate(&mut self, event: &TaskTerminate) {
        let state = self.tasks.entry(event.task_id).or_default();
        state.ready = None;
        state.terminated = true;
    }

    fn wake(&mut self, event: &WakeEvent) {
        let state = self.tasks.entry(event.woken_task_id).or_default();
        if state.terminated {
            return;
        }

        let evidence = ReadyEvidence {
            timestamp: MonoNs(event.timestamp_ns),
            kind: SchedulingDelayKind::Wake,
            waker_task_id: Some(event.waker_task_id),
        };
        if state.polling {
            if let Some(worker_id) = self.open_worker_by_task.get(&event.woken_task_id)
                && let Some(open) = self.open_by_worker.get_mut(worker_id)
            {
                // Wakes coalesce while a task is already scheduled. Keep the
                // first one until the readiness transition is consumed.
                open.wake_during_poll.get_or_insert(evidence);
            }
        } else if !state.end_unknown {
            state.ready.get_or_insert(evidence);
        }
    }

    fn poll_start(&mut self, event: &PollStart) {
        // A poll still open here lost its PollEnd, typically to a rotation that
        // cut this worker's buffer mid-poll: threads flush independently, so one
        // worker's stream can end early in a file while others run on, and the
        // missing PollEnd is sitting in the NEXT file.
        //
        // This PollStart bounds the poll only from above, and when it arrives on
        // a different worker the bound is "when the task next ran anywhere" -
        // which grows with how idle the task was, so the worst fabrications land
        // on the least busy tasks. Drop rather than guess.
        self.close_poll(
            event.worker_id,
            MonoNs(event.timestamp_ns),
            CloseReason::Unproven,
        );
        if let Some(other_worker) = self.open_worker_by_task.get(&event.task_id).copied()
            && other_worker != event.worker_id
        {
            self.close_poll(
                other_worker,
                MonoNs(event.timestamp_ns),
                CloseReason::Unproven,
            );
        }

        let state = self.tasks.entry(event.task_id).or_default();
        state.terminated = false;
        state.end_unknown = false;
        let readiness = state.ready.take();
        let task_instrumented = state.instrumented;
        state.polling = true;

        self.open_worker_by_task
            .insert(event.task_id, event.worker_id);
        self.open_by_worker.insert(
            event.worker_id,
            OpenPoll {
                start: MonoNs(event.timestamp_ns),
                worker_id: event.worker_id,
                task_id: event.task_id,
                spawn_loc: event.spawn_loc.clone(),
                scheduling_delay_ns: event.scheduling_delay_ns,
                readiness,
                task_instrumented,
                wake_during_poll: None,
            },
        );
    }

    fn poll_end(&mut self, event: &PollEnd) {
        self.close_poll(
            event.worker_id,
            MonoNs(event.timestamp_ns),
            CloseReason::Explicit,
        );
    }

    fn worker_park(&mut self, event: &WorkerPark) {
        self.close_poll(
            event.worker_id,
            MonoNs(event.timestamp_ns),
            CloseReason::Park,
        );
    }

    /// An unpark proves the worker was parked up to this instant, so a poll
    /// still open across it was not running: its `PollEnd`, and the park that
    /// would have bounded it, were both lost. The true end is unrecoverable.
    fn worker_unpark(&mut self, event: &super::events::WorkerUnpark) {
        self.close_poll(
            event.worker_id,
            MonoNs(event.timestamp_ns),
            CloseReason::Unproven,
        );
    }

    fn close_poll(&mut self, worker_id: u64, end: MonoNs, reason: CloseReason) {
        let Some(open) = self.open_by_worker.remove(&worker_id) else {
            return;
        };
        self.open_worker_by_task.remove(&open.task_id);

        let state = self.tasks.entry(open.task_id).or_default();
        state.polling = false;
        state.end_unknown = reason != CloseReason::Explicit;
        // Only an explicit PollEnd proves when the task stopped running, so only
        // it can turn a wake seen mid-poll into readiness for the next poll.
        if reason == CloseReason::Explicit
            && !state.terminated
            && let Some(mut wake) = open.wake_during_poll
        {
            wake.timestamp = end;
            wake.kind = SchedulingDelayKind::WakeDuringPoll;
            state.ready = Some(wake);
        }

        if reason == CloseReason::Unproven {
            self.end_unproven += 1;
            return;
        }

        self.records.push(PollRecord {
            start: open.start,
            end,
            worker_id: open.worker_id,
            task_id: open.task_id,
            spawn_loc: open.spawn_loc,
            scheduling_delay_ns: open.scheduling_delay_ns,
            readiness: open.readiness,
            task_instrumented: open.task_instrumented,
        });
    }
}

impl PollTimeline {
    pub(crate) fn reconstruct(events: &[TraceEvent]) -> Self {
        // Build a historical tid → worker binding timeline from all park/unpark
        // events.
        let mut tid_bindings: FxHashMap<u32, Vec<(MonoNs, u64)>> = FxHashMap::default();
        let mut tid_handoff_gaps: FxHashMap<u32, Vec<(MonoNs, MonoNs)>> = FxHashMap::default();
        struct WorkerTidState {
            current_tid: Option<u32>,
            last_seen_tid: u32,
            last_event: MonoNs,
        }
        let mut worker_tid_state: FxHashMap<u64, WorkerTidState> = FxHashMap::default();
        for event in events {
            let binding = match event {
                TraceEvent::WorkerPark(event) => Some((
                    MonoNs(event.timestamp_ns),
                    event.tid,
                    event.worker_id,
                    false,
                )),
                TraceEvent::WorkerUnpark(event) => {
                    Some((MonoNs(event.timestamp_ns), event.tid, event.worker_id, true))
                }
                _ => None,
            };
            let Some((timestamp, tid, worker_id, is_unpark)) = binding else {
                continue;
            };

            let bindings = tid_bindings.entry(tid).or_default();
            if bindings
                .last()
                .is_none_or(|(_, previous)| *previous != worker_id)
            {
                bindings.push((timestamp, worker_id));
            }

            if let Some(state) = worker_tid_state.get_mut(&worker_id) {
                let expected_tid = state.current_tid.unwrap_or(state.last_seen_tid);
                if expected_tid != tid {
                    let gap = (state.last_event, timestamp);
                    tid_handoff_gaps.entry(expected_tid).or_default().push(gap);
                    tid_handoff_gaps.entry(tid).or_default().push(gap);
                }
                state.current_tid = is_unpark.then_some(tid);
                state.last_seen_tid = tid;
                state.last_event = timestamp;
            } else {
                worker_tid_state.insert(
                    worker_id,
                    WorkerTidState {
                        current_tid: is_unpark.then_some(tid),
                        last_seen_tid: tid,
                        last_event: timestamp,
                    },
                );
            }
        }
        for gaps in tid_handoff_gaps.values_mut() {
            merge_intervals(gaps);
        }

        // Reconstruct poll spans and consume per-task readiness evidence
        // (spawns, wakes, terminations) in one timestamp-ordered pass.
        let mut reconstructor = Reconstructor::default();
        for event in events {
            match event {
                TraceEvent::TaskSpawn(event) => reconstructor.task_spawn(event),
                TraceEvent::TaskTerminate(event) => reconstructor.task_terminate(event),
                TraceEvent::Wake(event) => reconstructor.wake(event),
                TraceEvent::PollStart(event) => reconstructor.poll_start(event),
                TraceEvent::PollEnd(event) => reconstructor.poll_end(event),
                TraceEvent::WorkerPark(event) => reconstructor.worker_park(event),
                TraceEvent::WorkerUnpark(event) => reconstructor.worker_unpark(event),
                TraceEvent::CpuSample(_) => {}
            }
        }
        // Unclosed polls are segment-boundary artifacts and remain discarded.
        let end_unproven = reconstructor.end_unproven;
        let mut records = reconstructor.records;

        records.sort_unstable_by_key(|poll| poll.start);
        let mut by_worker: FxHashMap<u64, Vec<usize>> = FxHashMap::default();
        for (index, poll) in records.iter().enumerate() {
            by_worker.entry(poll.worker_id).or_default().push(index);
        }
        let sample_counts = vec![(0, 0); records.len()];
        Self {
            tid_bindings,
            tid_handoff_gaps,
            records,
            by_worker,
            sample_counts,
            end_unproven,
        }
    }

    /// Drop inferred readiness (spawn or wake evidence) whose pairing with its
    /// poll is not inside `window`, and return how many polls lost it. Direct
    /// `TaskMeta` measurements are kept: they do not depend on other events.
    pub(crate) fn drop_readiness_outside(&mut self, window: &CompleteWindow) -> u64 {
        let mut dropped = 0;
        for poll in &mut self.records {
            if poll
                .readiness
                .is_some_and(|ready| !window.contains(ready.timestamp, poll.start))
            {
                poll.readiness = None;
                // A measured delay wins over readiness, so nothing was lost.
                if poll.scheduling_delay_ns.is_none() {
                    dropped += 1;
                }
            }
        }
        dropped
    }

    /// Polls dropped because no event proved their end. A nonzero count means
    /// the file lost `PollEnd`s - usually to a rotation that cut a worker's
    /// buffer mid-poll, leaving the close in the next file.
    pub(crate) fn end_unproven(&self) -> u64 {
        self.end_unproven
    }

    /// Attribute one sample and return `(worker, poll_duration, spawn_location)`.
    pub(crate) fn attribute_sample(
        &mut self,
        tid: u32,
        timestamp: MonoNs,
        source: u8,
    ) -> (Option<u32>, Option<u64>, Option<String>) {
        // UNKNOWN=255 and BLOCKING=254 are off-runtime, represented as None.
        let worker = match self.worker_for_tid_at(tid, timestamp) {
            Some(worker) if worker < 254 => Some(worker as u32),
            _ => None,
        };
        let Some(worker_id) = worker else {
            return (None, None, None);
        };
        let Some(indices) = self.by_worker.get(&(worker_id as u64)) else {
            return (worker, None, None);
        };
        let position = indices.partition_point(|&index| self.records[index].start <= timestamp);
        if position == 0 {
            return (worker, None, None);
        }
        let poll_index = indices[position - 1];
        let poll = &self.records[poll_index];
        if timestamp < poll.start || timestamp >= poll.end {
            return (worker, None, None);
        }
        if source == 0 {
            self.sample_counts[poll_index].0 += 1;
        } else {
            self.sample_counts[poll_index].1 += 1;
        }
        (
            worker,
            Some(poll.end.saturating_sub(poll.start).raw()),
            poll.spawn_loc.as_deref().map(str::to_owned),
        )
    }

    pub(crate) fn records(&self) -> &[PollRecord] {
        &self.records
    }

    /// Resolve the worker bound to `tid` at a historical monotonic timestamp.
    ///
    pub(crate) fn worker_for_tid_at(&self, tid: u32, timestamp: MonoNs) -> Option<u64> {
        if self.tid_is_in_handoff_gap(tid, timestamp) {
            return None;
        }
        let bindings = self.tid_bindings.get(&tid)?;
        let index = bindings.partition_point(|(bound_at, _)| *bound_at <= timestamp);
        index.checked_sub(1).map(|index| bindings[index].1)
    }

    pub(crate) fn tid_is_in_handoff_gap(&self, tid: u32, timestamp: MonoNs) -> bool {
        self.tid_handoff_gaps.get(&tid).is_some_and(|gaps| {
            let index = gaps.partition_point(|(start, _)| *start <= timestamp);
            index > 0 && timestamp < gaps[index - 1].1
        })
    }

    pub(crate) fn resolved(
        &self,
        clock_offset: Option<ClockOffset>,
        host: &str,
        service: &str,
        date: &str,
    ) -> Vec<ResolvedPoll> {
        let host: Rc<str> = host.into();
        let service: Rc<str> = service.into();
        let date: Rc<str> = date.into();
        self.records
            .iter()
            .zip(&self.sample_counts)
            .map(|(poll, &(cpu_sample_count, sched_sample_count))| {
                let start = poll.start.to_wall_or_raw(clock_offset);
                let end = poll.end.to_wall_or_raw(clock_offset);
                // Prefer Tokio's direct measurement. Reconstructed spawn/wake
                // evidence remains the fallback for older traces and builds
                // without task schedule-latency tracking.
                let direct_readiness = poll.scheduling_delay_ns.map(|delay_ns| ReadyEvidence {
                    timestamp: MonoNs(poll.start.raw().saturating_sub(delay_ns)),
                    kind: SchedulingDelayKind::TaskMeta,
                    waker_task_id: None,
                });
                // Only trust inferred readiness that precedes the poll start;
                // a later timestamp would be a reconstruction artifact.
                let readiness = direct_readiness
                    .or_else(|| poll.readiness.filter(|ready| ready.timestamp <= poll.start));
                ResolvedPoll {
                    start_ns: start.raw(),
                    end_ns: end.raw(),
                    // Saturate defensively so corrupt clock data cannot underflow.
                    duration_ns: end.saturating_sub(start).raw(),
                    worker_id: poll.worker_id as u32,
                    task_id: poll.task_id,
                    spawn_loc: poll.spawn_loc.clone(),
                    cpu_sample_count,
                    sched_sample_count,
                    host: host.clone(),
                    service: service.clone(),
                    date: date.clone(),
                    ready_at_ns: readiness
                        .map(|ready| ready.timestamp.to_wall_or_raw(clock_offset).raw()),
                    scheduling_delay_ns: readiness
                        .map(|ready| poll.start.saturating_sub(ready.timestamp).raw()),
                    scheduling_delay_kind: readiness.map(|ready| ready.kind),
                    waker_task_id: readiness.and_then(|ready| ready.waker_task_id),
                    task_instrumented: poll.task_instrumented,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::decode::events::{WorkerPark, WorkerUnpark};

    #[test]
    fn historical_tid_mapping_resolves_remapped_tids_at_event_time() {
        let events = vec![
            TraceEvent::WorkerUnpark(WorkerUnpark {
                timestamp_ns: 10,
                worker_id: 1,
                tid: 100,
            }),
            TraceEvent::WorkerPark(WorkerPark {
                timestamp_ns: 20,
                worker_id: 1,
                tid: 100,
            }),
            TraceEvent::WorkerUnpark(WorkerUnpark {
                timestamp_ns: 30,
                worker_id: 2,
                tid: 200,
            }),
            TraceEvent::WorkerPark(WorkerPark {
                timestamp_ns: 40,
                worker_id: 3,
                tid: 200,
            }),
        ];

        let timeline = PollTimeline::reconstruct(&events);
        assert_eq!(timeline.worker_for_tid_at(100, MonoNs(15)), Some(1));
        assert_eq!(timeline.worker_for_tid_at(200, MonoNs(35)), Some(2));
        assert_eq!(timeline.worker_for_tid_at(200, MonoNs(45)), Some(3));
        assert_eq!(timeline.worker_for_tid_at(200, MonoNs(25)), None);
    }

    #[test]
    fn historical_tid_mapping_is_unknown_inside_handoff_gap() {
        let events = vec![
            TraceEvent::WorkerUnpark(WorkerUnpark {
                timestamp_ns: 10,
                worker_id: 1,
                tid: 100,
            }),
            TraceEvent::WorkerPark(WorkerPark {
                timestamp_ns: 20,
                worker_id: 1,
                tid: 200,
            }),
        ];

        let timeline = PollTimeline::reconstruct(&events);
        assert_eq!(timeline.worker_for_tid_at(100, MonoNs(15)), None);
        assert_eq!(timeline.worker_for_tid_at(200, MonoNs(15)), None);
        assert_eq!(timeline.worker_for_tid_at(100, MonoNs(20)), Some(1));
    }

    #[test]
    fn sample_attribution_uses_worker_bound_at_sample_time() {
        let events = vec![
            TraceEvent::WorkerUnpark(WorkerUnpark {
                timestamp_ns: 10,
                worker_id: 1,
                tid: 77,
            }),
            TraceEvent::PollStart(start_on(1, 20, 1)),
            TraceEvent::PollEnd(end_on(1, 30)),
            TraceEvent::WorkerUnpark(WorkerUnpark {
                timestamp_ns: 40,
                worker_id: 2,
                tid: 77,
            }),
            TraceEvent::PollStart(start_on(2, 50, 2)),
            TraceEvent::PollEnd(end_on(2, 60)),
        ];

        let mut timeline = PollTimeline::reconstruct(&events);
        assert_eq!(
            timeline.attribute_sample(77, MonoNs(25), 0),
            (Some(1), Some(10), Some("src/test.rs:1".to_string()))
        );
        assert_eq!(
            timeline.attribute_sample(77, MonoNs(55), 0),
            (Some(2), Some(10), Some("src/test.rs:1".to_string()))
        );
    }

    #[test]
    fn handoff_gaps_are_merged_for_binary_search() {
        let mut gaps = vec![
            (MonoNs(30), MonoNs(40)),
            (MonoNs(10), MonoNs(20)),
            (MonoNs(18), MonoNs(35)),
            (MonoNs(50), MonoNs(60)),
        ];

        merge_intervals(&mut gaps);

        assert_eq!(
            gaps,
            vec![(MonoNs(10), MonoNs(40)), (MonoNs(50), MonoNs(60))]
        );
    }

    #[test]
    fn poll_index_assigns_exit_at_stop_to_finishing_task() {
        let polls = [
            PollRecord {
                start: MonoNs(10),
                end: MonoNs(20),
                worker_id: 1,
                task_id: 7,
                spawn_loc: None,
                scheduling_delay_ns: None,
                readiness: None,
                task_instrumented: None,
            },
            PollRecord {
                start: MonoNs(20),
                end: MonoNs(30),
                worker_id: 1,
                task_id: 8,
                spawn_loc: None,
                scheduling_delay_ns: None,
                readiness: None,
                task_instrumented: None,
            },
        ];
        let index = PollIndex::new(&polls);

        assert_eq!(index.task_at_exit(1, MonoNs(20)), Some(7));
        assert_eq!(index.task_at(1, MonoNs(20)), Some(8));
    }

    fn start(timestamp_ns: u64, task_id: u64) -> PollStart {
        PollStart {
            timestamp_ns,
            worker_id: 0,
            task_id,
            spawn_loc: Some("src/test.rs:1".into()),
            scheduling_delay_ns: None,
        }
    }

    fn end(timestamp_ns: u64) -> PollEnd {
        PollEnd {
            timestamp_ns,
            worker_id: 0,
        }
    }

    fn start_on(worker_id: u64, timestamp_ns: u64, task_id: u64) -> PollStart {
        PollStart {
            timestamp_ns,
            worker_id,
            task_id,
            spawn_loc: Some("src/test.rs:1".into()),
            scheduling_delay_ns: None,
        }
    }

    fn end_on(worker_id: u64, timestamp_ns: u64) -> PollEnd {
        PollEnd {
            timestamp_ns,
            worker_id,
        }
    }

    #[test]
    fn complete_window_drops_head_readiness_before_every_worker_is_observed() {
        // Worker 1's events before 300 were left in the previous file, so the
        // spawn at 200 may not be followed by this task's first poll.
        let events = [
            TraceEvent::PollStart(start_on(0, 100, 1)),
            TraceEvent::PollEnd(end_on(0, 110)),
            TraceEvent::TaskSpawn(TaskSpawn {
                timestamp_ns: 200,
                task_id: 7,
                instrumented: None,
            }),
            TraceEvent::PollStart(start_on(1, 300, 7)),
            TraceEvent::PollEnd(end_on(1, 310)),
            TraceEvent::Wake(WakeEvent {
                timestamp_ns: 400,
                waker_task_id: 1,
                woken_task_id: 7,
            }),
            TraceEvent::PollStart(start_on(1, 420, 7)),
            TraceEvent::PollEnd(end_on(1, 430)),
            TraceEvent::PollStart(start_on(0, 900, 1)),
            TraceEvent::PollEnd(end_on(0, 910)),
        ];
        let window = CompleteWindow::of(&events, None, &FxHashMap::default(), true).unwrap();
        assert_eq!(
            window,
            CompleteWindow {
                start: MonoNs(300),
                end: MonoNs(430),
                cut_poll_ends: vec![],
            }
        );

        let mut timeline = PollTimeline::reconstruct(&events);
        assert_eq!(timeline.drop_readiness_outside(&window), 1);
        let delays: Vec<_> = timeline
            .resolved(None, "host", "service", "date")
            .into_iter()
            .filter(|poll| poll.task_id == 7)
            .map(|poll| poll.scheduling_delay_ns)
            .collect();
        assert_eq!(delays, [None, Some(20)]);
    }

    #[test]
    fn a_measured_delay_outside_the_window_is_kept_and_not_counted_as_dropped() {
        // The spawn at 200 is before worker 1's first event, but Tokio measured
        // the first poll's delay directly, so nothing depends on missing events.
        let events = [
            TraceEvent::PollStart(start_on(0, 100, 1)),
            TraceEvent::PollEnd(end_on(0, 110)),
            TraceEvent::TaskSpawn(TaskSpawn {
                timestamp_ns: 200,
                task_id: 7,
                instrumented: None,
            }),
            TraceEvent::PollStart(PollStart {
                scheduling_delay_ns: Some(15),
                ..start_on(1, 300, 7)
            }),
            TraceEvent::PollEnd(end_on(1, 310)),
            TraceEvent::PollStart(start_on(0, 900, 1)),
            TraceEvent::PollEnd(end_on(0, 910)),
        ];
        let window = CompleteWindow::of(&events, None, &FxHashMap::default(), true).unwrap();
        let mut timeline = PollTimeline::reconstruct(&events);
        assert_eq!(timeline.drop_readiness_outside(&window), 0);
        let delays: Vec<_> = timeline
            .resolved(None, "host", "service", "date")
            .into_iter()
            .filter(|poll| poll.task_id == 7)
            .map(|poll| poll.scheduling_delay_ns)
            .collect();
        assert_eq!(delays, [Some(15)]);
    }

    /// Worker 1's first event is at 300. `opened_before`: the file opened at
    /// 150, so every event after that is in this file, worker 1 was parked,
    /// not cut, and the spawn at 200 still explains task 7's first poll.
    /// `opened_after`: an open after the latest first event cannot narrow it.
    #[rstest::rstest]
    #[case::opened_before(Some(150), 150, Some(100))]
    #[case::opened_after(Some(350), 300, None)]
    #[case::open_unknown(None, 300, None)]
    fn a_worker_parked_across_the_file_open_does_not_narrow_the_window(
        #[case] opened: Option<u64>,
        #[case] expected_start: u64,
        #[case] expected_delay: Option<u64>,
    ) {
        let events = [
            TraceEvent::PollStart(start_on(0, 100, 1)),
            TraceEvent::PollEnd(end_on(0, 110)),
            TraceEvent::TaskSpawn(TaskSpawn {
                timestamp_ns: 200,
                task_id: 7,
                instrumented: None,
            }),
            TraceEvent::PollStart(start_on(1, 300, 7)),
            TraceEvent::PollEnd(end_on(1, 310)),
            TraceEvent::PollStart(start_on(0, 900, 1)),
            TraceEvent::PollEnd(end_on(0, 910)),
        ];
        let window =
            CompleteWindow::of(&events, opened.map(MonoNs), &FxHashMap::default(), true).unwrap();
        assert_eq!(window.start, MonoNs(expected_start));
        let mut timeline = PollTimeline::reconstruct(&events);
        timeline.drop_readiness_outside(&window);
        let delay = timeline
            .resolved(None, "host", "service", "date")
            .into_iter()
            .find(|poll| poll.task_id == 7)
            .unwrap()
            .scheduling_delay_ns;
        assert_eq!(delay, expected_delay);
    }

    /// Only a runtime with a worker here can hide polls of a task that is
    /// here; the writer keeps a dropped runtime's entry.
    #[rstest::rstest]
    #[case::runtime_partly_here(&[("main", &[0, 1][..])], None)]
    #[case::dropped_runtime_ignored(&[("main", &[0][..]), ("init", &[5, 6][..])], Some(910))]
    fn a_listed_runtime_bounds_the_window_only_when_partly_here(
        #[case] runtimes: &[(&str, &[u64])],
        #[case] end: Option<u64>,
    ) {
        let events = [
            TraceEvent::PollStart(start_on(0, 100, 1)),
            TraceEvent::PollEnd(end_on(0, 110)),
            TraceEvent::PollStart(start_on(0, 900, 1)),
            TraceEvent::PollEnd(end_on(0, 910)),
        ];
        let runtimes = runtimes
            .iter()
            .map(|(name, ids)| (name.to_string(), ids.to_vec()))
            .collect();
        let window = CompleteWindow::of(&events, None, &runtimes, true).unwrap();
        match end {
            Some(end) => assert_eq!(window.end, MonoNs(end)),
            None => assert!(window.start > window.end),
        }
    }

    #[test]
    fn sentinel_worker_ids_do_not_bound_the_window() {
        // A PollEnd on the UNKNOWN (255) or BLOCKING (254) sentinel is not a
        // worker's stream; counted as one, it would collapse the window to 500.
        let events = [
            TraceEvent::PollStart(start_on(0, 100, 1)),
            TraceEvent::PollEnd(end_on(255, 500)),
            TraceEvent::PollEnd(end_on(254, 500)),
            TraceEvent::PollStart(start_on(0, 900, 1)),
            TraceEvent::PollEnd(end_on(0, 910)),
        ];
        assert_eq!(
            CompleteWindow::of(&events, None, &FxHashMap::default(), true),
            Some(CompleteWindow {
                start: MonoNs(100),
                end: MonoNs(910),
                cut_poll_ends: vec![],
            })
        );
    }

    #[test]
    fn complete_window_without_an_instant_covering_every_worker_drops_all_inference() {
        let events = [
            TraceEvent::Wake(WakeEvent {
                timestamp_ns: 90,
                waker_task_id: 1,
                woken_task_id: 7,
            }),
            TraceEvent::PollStart(start_on(0, 100, 7)),
            TraceEvent::PollEnd(end_on(0, 110)),
            TraceEvent::PollStart(start_on(1, 300, 2)),
            TraceEvent::PollEnd(end_on(1, 310)),
        ];
        let window = CompleteWindow::of(&events, None, &FxHashMap::default(), true).unwrap();
        assert!(window.start > window.end);
        let mut timeline = PollTimeline::reconstruct(&events);
        assert_eq!(timeline.drop_readiness_outside(&window), 1);
        assert!(
            timeline
                .resolved(None, "host", "service", "date")
                .iter()
                .all(|poll| poll.scheduling_delay_ns.is_none())
        );
    }

    #[test]
    fn spawn_infers_first_poll_without_wake_events() {
        let mut reconstructor = Reconstructor::default();
        reconstructor.task_spawn(&TaskSpawn {
            timestamp_ns: 100,
            task_id: 7,
            instrumented: Some(false),
        });
        reconstructor.poll_start(&start(160, 7));
        reconstructor.poll_end(&end(180));
        reconstructor.poll_start(&start(500, 7));
        reconstructor.poll_end(&end(520));

        assert_eq!(reconstructor.records.len(), 2);
        let first = reconstructor.records[0].readiness.unwrap();
        assert_eq!(first.timestamp, MonoNs(100));
        assert_eq!(first.kind, SchedulingDelayKind::Spawn);
        assert_eq!(reconstructor.records[0].task_instrumented, Some(false));
        assert!(
            reconstructor.records[1].readiness.is_none(),
            "later polls without wake evidence must remain unknown"
        );
    }

    #[test]
    fn task_meta_schedule_latency_overrides_inferred_readiness() {
        let mut poll_start = start(300, 7);
        poll_start.scheduling_delay_ns = Some(50);
        let events = [
            TraceEvent::TaskSpawn(TaskSpawn {
                timestamp_ns: 100,
                task_id: 7,
                instrumented: Some(false),
            }),
            TraceEvent::PollStart(poll_start),
            TraceEvent::PollEnd(end(320)),
        ];

        let poll = PollTimeline::reconstruct(&events)
            .resolved(None, "host", "service", "date")
            .pop()
            .unwrap();
        assert_eq!(poll.ready_at_ns, Some(250));
        assert_eq!(poll.scheduling_delay_ns, Some(50));
        assert_eq!(
            poll.scheduling_delay_kind,
            Some(SchedulingDelayKind::TaskMeta)
        );
        assert_eq!(poll.waker_task_id, None);
    }

    #[test]
    fn idle_wake_measures_next_poll_and_coalesces_to_earliest_wake() {
        let mut reconstructor = Reconstructor::default();
        reconstructor.wake(&WakeEvent {
            timestamp_ns: 200,
            waker_task_id: 11,
            woken_task_id: 7,
        });
        reconstructor.wake(&WakeEvent {
            timestamp_ns: 250,
            waker_task_id: 12,
            woken_task_id: 7,
        });
        reconstructor.poll_start(&start(300, 7));
        reconstructor.poll_end(&end(320));

        let ready = reconstructor.records[0].readiness.unwrap();
        assert_eq!(ready.timestamp, MonoNs(200));
        assert_eq!(ready.kind, SchedulingDelayKind::Wake);
        assert_eq!(ready.waker_task_id, Some(11));
    }

    #[test]
    fn wake_during_poll_becomes_ready_at_explicit_poll_end() {
        let mut reconstructor = Reconstructor::default();
        reconstructor.poll_start(&start(100, 7));
        reconstructor.wake(&WakeEvent {
            timestamp_ns: 150,
            waker_task_id: 11,
            woken_task_id: 7,
        });
        reconstructor.poll_end(&end(200));
        reconstructor.poll_start(&start(500, 7));
        reconstructor.poll_end(&end(520));

        let ready = reconstructor.records[1].readiness.unwrap();
        assert_eq!(ready.timestamp, MonoNs(200));
        assert_eq!(ready.kind, SchedulingDelayKind::WakeDuringPoll);
        assert_eq!(ready.waker_task_id, Some(11));
    }

    #[test]
    fn synthetic_poll_close_does_not_infer_mid_poll_readiness() {
        let mut reconstructor = Reconstructor::default();
        reconstructor.poll_start(&start(100, 7));
        reconstructor.wake(&WakeEvent {
            timestamp_ns: 150,
            waker_task_id: 11,
            woken_task_id: 7,
        });
        // A second PollStart closes the first poll synthetically because its
        // PollEnd is missing. The wake cannot establish the true ready time.
        reconstructor.poll_start(&start(500, 7));
        reconstructor.poll_end(&end(520));

        // The synthetically closed poll is dropped - a PollStart bounds the
        // stranded poll only from above - so the explicitly ended one is the
        // single record, and the mid-poll wake did not become its readiness.
        assert_eq!(reconstructor.records.len(), 1);
        assert_eq!(reconstructor.records[0].start, MonoNs(500));
        assert!(reconstructor.records[0].readiness.is_none());
        assert_eq!(reconstructor.end_unproven, 1);
    }

    fn park(timestamp_ns: u64) -> TraceEvent {
        TraceEvent::WorkerPark(WorkerPark {
            timestamp_ns,
            worker_id: 0,
            tid: 100,
        })
    }

    fn unpark(timestamp_ns: u64) -> TraceEvent {
        TraceEvent::WorkerUnpark(WorkerUnpark {
            timestamp_ns,
            worker_id: 0,
            tid: 100,
        })
    }

    /// A park bounds the poll it interrupts: the worker parks on its own thread
    /// straight after the poll yields, so the span is real even with the
    /// `PollEnd` missing.
    #[test]
    fn park_bounds_a_poll_whose_end_was_lost() {
        let events = vec![
            TraceEvent::PollStart(start(1_000, 7)),
            park(1_100),
            unpark(31_000),
            TraceEvent::PollStart(start(31_000, 8)),
            TraceEvent::PollEnd(end(31_100)),
        ];

        let timeline = PollTimeline::reconstruct(&events);
        let spans: Vec<_> = timeline
            .records()
            .iter()
            .map(|p| (p.task_id, p.start.raw(), p.end.raw()))
            .collect();
        assert_eq!(spans, vec![(7, 1_000, 1_100), (8, 31_000, 31_100)]);
    }

    /// An unpark proves the worker was parked, so a poll still open across it
    /// was not running. Its true end is unrecoverable and must not be invented
    /// from the next `PollStart`.
    #[test]
    fn unpark_refutes_a_poll_left_open_across_an_idle_stretch() {
        let events = vec![
            TraceEvent::PollStart(start(1_000, 7)),
            // PollEnd and WorkerPark both lost to a rotation cut.
            unpark(31_000),
            TraceEvent::PollStart(start(31_000, 8)),
            TraceEvent::PollEnd(end(31_100)),
        ];

        let timeline = PollTimeline::reconstruct(&events);
        let spans: Vec<_> = timeline
            .records()
            .iter()
            .map(|p| (p.task_id, p.start.raw(), p.end.raw()))
            .collect();
        assert_eq!(
            spans,
            vec![(8, 31_000, 31_100)],
            "the idle stretch must not surface as a poll of task 7"
        );
    }

    /// The shape a forced rotation actually produces, and the one that caused
    /// the reported 33.6ms phantom: threads flush independently, so worker 0's
    /// stream ends mid-poll while worker 1's runs on. The task is next polled on
    /// worker 1 much later, and the cross-worker close in `poll_start` used to
    /// emit the whole interval as worker 0's poll.
    ///
    /// The bound here is "when the task next ran ANYWHERE", so it grows with how
    /// idle the task was - a metric anti-correlated with the long-poll signal it
    /// pollutes. Worker 0's poll is unrecoverable from this file alone (its
    /// PollEnd is in the next one) and must not be emitted.
    #[test]
    fn a_rotation_cut_does_not_become_a_poll_on_the_stale_worker() {
        let events = vec![
            TraceEvent::PollStart(start_on(0, 1_000, 7)),
            // Worker 0's buffer ends here; its PollEnd landed in the next file.
            TraceEvent::PollStart(start_on(1, 34_000, 7)),
            TraceEvent::PollEnd(end_on(1, 34_100)),
        ];

        let timeline = PollTimeline::reconstruct(&events);
        let spans: Vec<_> = timeline
            .records()
            .iter()
            .map(|p| (p.worker_id, p.task_id, p.start.raw(), p.end.raw()))
            .collect();
        assert_eq!(
            spans,
            vec![(1, 7, 34_000, 34_100)],
            "the rotation gap must not surface as a 33us poll on worker 0"
        );
        assert_eq!(timeline.end_unproven(), 1);
    }

    /// With every event in the gap dropped, a later `PollStart` is the only
    /// thing that can close the stranded poll - and it is not evidence of when
    /// the poll ended, so no span may be emitted.
    #[test]
    fn poll_start_does_not_invent_a_span_across_an_unobserved_gap() {
        let events = vec![
            TraceEvent::PollStart(start(1_000, 7)),
            // Recording off: PollEnd, park and unpark all lost.
            TraceEvent::PollStart(start(31_000, 8)),
            TraceEvent::PollEnd(end(31_100)),
        ];

        let timeline = PollTimeline::reconstruct(&events);
        let spans: Vec<_> = timeline
            .records()
            .iter()
            .map(|p| (p.task_id, p.start.raw(), p.end.raw()))
            .collect();
        assert_eq!(
            spans,
            vec![(8, 31_000, 31_100)],
            "an unproven end must not become a 30us poll of task 7"
        );
    }
}
