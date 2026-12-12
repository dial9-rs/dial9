// Once-per-trace derivations, computed once and shared by EVERY consumer.
//
// buildWorkerSpans and buildSpanData each scan the whole event stream and, on a
// 13M-event trace, each allocate on the order of a gigabyte. Seven load-frame
// consumers used to run them independently; these caches collapse that to one
// reconstruction per trace, keyed on ParsedTrace identity, so a reparse
// invalidates but a pan or a selection change never does.
//
// This lives in lib/trace rather than beside the lanes component because the
// spans/events/queue tracks, the minimap, the issues rail and task-detail all
// read it, and none of them render lanes.

import {
  EVENT_TYPES,
  attachCpuSamples,
  buildSpanData,
  buildWorkerSpans,
  computeRuntimeGroups,
  computeSchedulingDelays,
} from "./index.js";
import type { SpanData } from "./index.js";
import { ColumnarEvents } from "./columnar-events.js";
import { WakeIndex } from "./wake-index.js";
import { QueueSampleIndex } from "./queue-samples.js";
import {
  buildWorkerSpansColumnarStore,
  buildWorkerSpansColumnarStoreChunked,
} from "./worker-spans-columnar.js";
import { buildSpanDataColumnar } from "./span-data-columnar.js";
import { measureSpan } from "./load-perf.js";
import {
  fatLanes,
  laneSource,
  type ColumnarWorkerSpans,
  type LaneSource,
  type LaneWorkerSpans,
} from "./columnar-worker-spans.js";
import type { ParsedTrace, RuntimeGroup, SchedDelay } from "../../types/trace.js";
import type { SchedDelayList } from "./sched-delays.js";
import {
  computeRuntimeMetrics,
  type RuntimeMetrics,
} from "./runtime-metrics-model.js";

/** The distinct worker ids in a trace, in runtime-group render order: scan
 *  non-queue/non-wake events for the worker set, then reorder to match the
 *  runtime groups so grouped lanes render in group order; single-runtime
 *  traces stay simple-sorted. */
export function deriveWorkerIds(trace: ParsedTrace): number[] {
  return deriveRuntimeGroups(trace).flatMap((g) => g.workerIds);
}

/**
 * The distinct worker ids on lifecycle events, sorted ascending. Queue samples
 * and wake events are skipped: their `workerId` is a queue/target, not a worker
 * that ran anything, so counting them would invent lanes.
 *
 * This is the SET; callers that need render order wrap it in
 * deriveRuntimeGroups. Consumers that only count workers (POI detectors, the
 * minimap ticks) take it directly.
 */
const workerIdsCache = new WeakMap<ParsedTrace, number[]>();

export function lifecycleWorkerIds(trace: ParsedTrace): number[] {
  const cached = workerIdsCache.get(trace);
  if (cached !== undefined) return cached;
  // A FULL event scan, and on the columnar path each step allocates a fresh
  // iterator result and reads through view getters. Several consumers (POI
  // source, minimap ticks, runtime groups, task detail) each ran their own copy
  // on the load frame; memoizing collapses them to one.
  const set = new Set<number>();
  for (const e of trace.events) {
    if (e.eventType === EVENT_TYPES.QueueSample || e.eventType === EVENT_TYPES.WakeEvent) {
      continue;
    }
    set.add(e.workerId);
  }
  const ids = [...set].sort((a, b) => a - b);
  workerIdsCache.set(trace, ids);
  return ids;
}

const runtimeGroupsCache = new WeakMap<ParsedTrace, RuntimeGroup[]>();

/** The runtime groups in render order: the lifecycle worker set, grouped by
 *  runtime. A single-runtime trace yields one group; the lanes renderer draws
 *  headers only when there is more than one. */
export function deriveRuntimeGroups(trace: ParsedTrace): RuntimeGroup[] {
  const cached = runtimeGroupsCache.get(trace);
  if (cached !== undefined) return cached;
  const groups = computeRuntimeGroups(lifecycleWorkerIds(trace), trace.runtimeWorkers);
  runtimeGroupsCache.set(trace, groups);
  return groups;
}

const runtimeMetricsCache = new WeakMap<ParsedTrace, RuntimeMetrics>();

/** Per-runtime scheduler metrics (each runtime's alive-task + global-queue
 *  series, plus the summed process-wide global-queue timeline), derived once
 *  from the trace's `runtimeMetrics` side-channel. */
export function deriveRuntimeMetrics(trace: ParsedTrace): RuntimeMetrics {
  const cached = runtimeMetricsCache.get(trace);
  if (cached !== undefined) return cached;
  const metrics = computeRuntimeMetrics(trace);
  runtimeMetricsCache.set(trace, metrics);
  return metrics;
}

/** The inputs every POI detector needs, derived once per trace. */
export interface DetectorInputs {
  workerIds: number[];
  /** Which representation the detectors scan (columnar columns or fat spans). */
  lanes: LaneSource;
  schedDelays: SchedDelayList | SchedDelay[];
  /**
   * Gates "off-cpu-active". `thread_cpu_time_nanos()` returns a hardcoded 0 off
   * Linux, so every active period on a workstation trace reports ratio 0 and an
   * ungated detector would flag all of them. Derived from the data, never from
   * `trace.hasCpuTime` - trace_parser.js hardcodes that true at finalize.
   */
  hasWorkerCpuTime: boolean;
}

/** `end > start` is load-bearing: both builders fall back to `ratio = 1.0` when
 *  the wall delta is not positive, so an unpark and park sharing a timestamp
 *  would otherwise vouch for a trace with no CPU-time readings at all. */
function anyWorkerCpuTime(lanes: LaneSource): boolean {
  if (lanes.columnar) return lanes.store.anyActiveCpuTime();
  for (const lane of Object.values(lanes.workerSpans)) {
    for (const a of lane.actives) if (a.ratio > 0 && a.end > a.start) return true;
  }
  return false;
}

const detectorInputsCache = new WeakMap<ParsedTrace, DetectorInputs>();

/**
 * The shared POI-detector inputs: worker id set, lane source, scheduling delays.
 *
 * The issues rail and the minimap ticks each built this independently, so
 * `schedulingDelays` ran twice per trace - and it materializes a full PollView
 * per delay, so it is far from free. Both now share one result.
 */
export function sharedDetectorInputs(trace: ParsedTrace): DetectorInputs {
  const cached = detectorInputsCache.get(trace);
  if (cached !== undefined) return cached;

  const workerIds = lifecycleWorkerIds(trace);
  // buildWorkerSpans + attachCpuSamples applied once, so the "cpu-sampled"
  // detector sees the already-attached poll samples.
  const spanResult = sharedWorkerSpans(trace);
  // Columnar path: scan raw columns. The frozen computeSchedulingDelays would
  // materialize every poll from the flyweight views.
  const lanes = laneSource(columnarWorkerStoreFor(trace), spanResult.workerSpans);
  const schedDelays = measureSpan("schedDelays", () =>
    lanes.columnar
      ? lanes.store.schedulingDelays(workerIds, spanResult.wakeIndex, trace.completeWindow ?? null)
      : computeSchedulingDelays(
          lanes.workerSpans,
          workerIds,
          spanResult.wakesByTask ?? {},
          { completeWindow: trace.completeWindow ?? null },
        ),
  );

  const inputs: DetectorInputs = {
    workerIds,
    lanes,
    schedDelays,
    hasWorkerCpuTime: anyWorkerCpuTime(lanes),
  };
  detectorInputsCache.set(trace, inputs);
  return inputs;
}

/** Work between yields: long enough to keep the pacing overhead small, short
 *  enough to leave a frame budget room to paint. */
const SLICE_BUDGET_MS = 12;

/**
 * Build the derivation up front, in slices, so it does not land whole inside
 * the first render over a new trace. On a large trace that is seconds of
 * blocked main thread, which cannot paint a label or tick a timer.
 *
 * Both halves are the same work the lazy path does, written into the same
 * caches, so every consumer stays synchronous and finds the result already
 * there.
 *
 * `onProgress` gets 0..1 across both halves, weighted by their measured share.
 * Columnar traces only - the fat path is small by construction.
 */
export async function warmDerived(
  trace: ParsedTrace,
  onProgress: (fraction: number) => void,
  yieldToEventLoop: () => Promise<void>,
): Promise<void> {
  const ev = trace.events;
  if (!(ev instanceof ColumnarEvents)) return;
  if (workerSpansCache.has(trace) && detectorInputsCache.has(trace)) return;

  /** Reconstruct's measured share of the two halves; the rest is sched delays. */
  const RECONSTRUCT_SHARE = 0.7;

  // The generators yield far more often than the page needs to repaint, and
  // charging a frame for each one costs more than the work it paces. Run slices
  // back to back until the budget is spent, then give the frame away once.
  let sliceStart = performance.now();
  const breathe = async (): Promise<void> => {
    if (performance.now() - sliceStart < SLICE_BUDGET_MS) return;
    await yieldToEventLoop();
    sliceStart = performance.now();
  };

  const build = buildWorkerSpansColumnarStoreChunked(
    ev, deriveWorkerIds(trace), trace.maxTs ?? 0, trace.blockInPlaceGaps,
  );
  let step = build.next();
  while (!step.done) {
    onProgress(step.value * RECONSTRUCT_SHARE);
    await breathe();
    step = build.next();
  }
  const result = step.value;

  if (trace.cpuSamples && trace.cpuSamples.length > 0) {
    result.store.attachCpuSamples(trace.cpuSamples as never);
    await yieldToEventLoop();
    sliceStart = performance.now();
  }
  columnarStoreCache.set(trace, result.store);
  finishEventColumns(trace, ev);
  const spanResult: LaneWorkerSpans = {
    workerSpans: result.store.workerLanes(),
    perWorker: {},
    queueSamples: result.queueSamples,
    queueSampleIndex: result.queueSampleIndex,
    maxLocalQueue: result.maxLocalQueue,
    wakeIndex: result.wakeIndex,
  };
  workerSpansCache.set(trace, spanResult);

  const workerIds = lifecycleWorkerIds(trace);
  const delays = result.store.schedulingDelaysChunked(
    workerIds, result.wakeIndex, trace.completeWindow ?? null,
  );
  let d = delays.next();
  while (!d.done) {
    onProgress(RECONSTRUCT_SHARE + d.value * (1 - RECONSTRUCT_SHARE));
    await breathe();
    d = delays.next();
  }
  const lanes = laneSource(result.store, spanResult.workerSpans);
  detectorInputsCache.set(trace, {
    workerIds,
    lanes,
    schedDelays: d.value,
    hasWorkerCpuTime: anyWorkerCpuTime(lanes),
  });
  onProgress(1);
}

/**
 * Bins in the minimap's whole-trace density strip. It lives here because the
 * bins are computed and cached while the event columns are still alive, so no
 * caller can ask for a different resolution afterwards.
 */
export const TRACE_DENSITY_RESOLUTION = 256;

const densityCache = new WeakMap<ParsedTrace, number[] | null>();

/**
 * Whole-trace event density for the minimap strip, binned at
 * {@link TRACE_DENSITY_RESOLUTION}. Columnar traces only; the fat path has no
 * release to work around. Building the worker spans is what fills it.
 */
export function traceDensityBins(trace: ParsedTrace): number[] | null {
  const cached = densityCache.get(trace);
  if (cached !== undefined) return cached;
  sharedWorkerSpans(trace);
  return densityCache.get(trace) ?? null;
}

/**
 * Run the last reads of the event columns, then drop them. Everything after
 * this renders from the worker-span store, the wake index and the queue
 * samples, which the reconstruction has already built.
 *
 * The minimap's density strip and the lifecycle worker-id scan also walk the
 * columns, so both are memoized here before the drop. Both builders of the
 * worker spans call this: sharedWorkerSpans, and warmDerived, which builds the
 * store directly.
 */
function finishEventColumns(trace: ParsedTrace, ev: ColumnarEvents): void {
  computeDensity(trace, ev);
  lifecycleWorkerIds(trace);
  ev.release();
}

function computeDensity(trace: ParsedTrace, ev: ColumnarEvents): void {
  const { minTs, maxTs } = trace;
  densityCache.set(
    trace,
    minTs == null || maxTs == null || maxTs <= minTs
      ? null
      : ev.densityBins(minTs, maxTs, TRACE_DENSITY_RESOLUTION),
  );
}

/** Keyed on trace identity, so a reparse invalidates but a pan never does. */
const workerSpansCache = new WeakMap<ParsedTrace, LaneWorkerSpans>();

/**
 * buildWorkerSpans computed ONCE per trace and shared across EVERY eager
 * load-frame consumer (lanes, spans/queue/events tracks, minimap POIs, issues
 * rail, task detail). Each used to rebuild it independently -> 7 full
 * O(events) span reconstructions on the single load frame, each ~1.9 GB for a
 * 13M-event trace and each retained in its own cache. Sharing one collapses
 * that to a single reconstruction.
 *
 * SAFETY: attachCpuSamples - the ONLY cross-consumer mutation - is applied
 * HERE, once, so the shared result carries cpu samples for the consumers that
 * render them (lanes, rail, overlay) while read-only consumers (minimap, queue,
 * spans/events tracks, task detail) simply ignore the extra poll fields. Its
 * writes are deterministic (sample.spawnLoc/inPoll on the shared trace.cpuSamples
 * take the same values every run), so attaching once reproduces the old
 * per-consumer result. buildWorkerSpans output is a per-worker dict keyed by the
 * event workers, independent of worker-id ORDER, and every caller derives the
 * same worker-id SET (or a subset it only reads back), so one result is correct
 * for all.
 */
export function sharedWorkerSpans(trace: ParsedTrace): LaneWorkerSpans {
  let r = workerSpansCache.get(trace);
  if (r === undefined) {
    const ev = trace.events;
    if (ev instanceof ColumnarEvents) {
      // Big-trace (main-thread) path: build the typed-array span store DIRECTLY
      // (no fat poll/park/active objects) and hand render/models columnar lane
      // VIEWS. The worker path (plain-array events) is untouched below.
      const built = measureSpan("reconstruct", () =>
        buildWorkerSpansColumnarStore(
          ev, deriveWorkerIds(trace), trace.maxTs ?? 0, trace.blockInPlaceGaps,
        ),
      );
      if (trace.cpuSamples && trace.cpuSamples.length > 0) {
        // Frozen-core CpuSample[] bridges to the columnar store's sample type
        // (it reads only the common fields); same `as never` idiom as poi.ts.
        measureSpan("attachCpuSamples", () =>
          built.store.attachCpuSamples(trace.cpuSamples as never),
        );
      }
      columnarStoreCache.set(trace, built.store);
      finishEventColumns(trace, ev);
      r = {
        workerSpans: built.store.workerLanes(),
        perWorker: {},
        queueSamples: built.queueSamples,
        queueSampleIndex: built.queueSampleIndex,
        maxLocalQueue: built.maxLocalQueue,
        wakeIndex: built.wakeIndex,
      };
    } else {
      const fat = buildWorkerSpans(
        trace.events,
        deriveWorkerIds(trace),
        trace.maxTs ?? 0,
        trace.blockInPlaceGaps,
      );
      // Guard cpuSamples: a real ParsedTrace always has the array, but some
      // consumers previously never touched it (minimap/queue/task-detail), so
      // their unit-test mock traces omit it.
      if (trace.cpuSamples && trace.cpuSamples.length > 0) {
        attachCpuSamples(trace.cpuSamples, fat.workerSpans);
      }
      // Wrap the frozen builder's maps so consumers see one interface.
      r = {
        ...fat,
        wakeIndex: WakeIndex.fromRecords(fat.wakesByTask),
        queueSampleIndex: QueueSampleIndex.fromRecordMap(fat.workerQueueSamples),
      };
    }
    workerSpansCache.set(trace, r);
  }
  return r;
}

/** The columnar span store for a trace, when it loaded on the main-thread
 * columnar path (undefined for the worker/fat path). Set by sharedWorkerSpans;
 * read by sharedSpanData to build span data over columns. */
const columnarStoreCache = new WeakMap<ParsedTrace, ColumnarWorkerSpans>();

/**
 * The columnar worker-span store for a trace, or undefined on the fat/worker
 * path. Ensures the shared reconstruction has run. POI/minimap detectors use it
 * to scan raw columns instead of materializing the flyweight lane views (which
 * the frozen filterPointsOfInterest / computeSchedulingDelays would do).
 */
export function columnarWorkerStoreFor(trace: ParsedTrace): ColumnarWorkerSpans | undefined {
  sharedWorkerSpans(trace);
  return columnarStoreCache.get(trace);
}

const spanDataCache = new WeakMap<ParsedTrace, SpanData>();

/**
 * buildSpanData (tracing-span reconstruction from customEvents) computed ONCE
 * per trace and shared across the lanes + spans-track + overlay derivations,
 * which previously each rebuilt it (~0.9 GB of span objects per copy for a
 * 13M-event trace). buildSpanData is read-only over its inputs and its output
 * spans are never mutated cross-consumer, so one result is safe to share.
 */
export function sharedSpanData(trace: ParsedTrace): SpanData {
  let r = spanDataCache.get(trace);
  if (r === undefined) {
    // Ensure the worker spans (and, on the columnar path, the store) are built.
    const workerSpans = sharedWorkerSpans(trace).workerSpans;
    const store = columnarStoreCache.get(trace);
    const spanEvents = trace.spanEvents;
    const columnar = store !== undefined && spanEvents !== undefined;
    r = measureSpan("spanData", () =>
      columnar
        ? buildSpanDataColumnar(
            spanEvents!,
            store!,
            trace.tidBindings,
            trace.blockInPlaceGaps,
          )
        : buildSpanData(
            trace.customEvents,
            fatLanes(workerSpans),
            trace.tidBindings,
            trace.blockInPlaceGaps,
          ),
    );
    spanDataCache.set(trace, r);
    if (columnar) spanEvents!.release();
  }
  return r;
}
