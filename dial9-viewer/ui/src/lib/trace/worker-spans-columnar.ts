// Columnar reimplementation of the frozen core's buildWorkerSpans
// (trace_analysis.js). The frozen version RETAINS event objects (pushes them
// into per-worker buckets, sorts, re-iterates), which is incompatible with the
// flyweight columnar store. This version retains INDICES into the column store,
// sorts indices by the ts column, and runs the identical span state machine
// reading fields by index. Output is field-for-field identical to the frozen
// function (verified in worker-spans-columnar.test.ts) EXCEPT `perWorker`, which
// no consumer reads (it returns index buckets instead of event objects).
//
// The span state machine emits through a SpanEmitter so the SAME reconstruction
// feeds either the fat WorkerLane dict (FatSpanEmitter, the default - keeps the
// frozen-parity output + test) or the typed-array store directly
// (StoreSpanEmitter, the big-trace path - never builds a fat span object).
//
// Keep this in lockstep with trace_analysis.js buildWorkerSpans (lines ~438-625).

import { EVT } from "./columnar-events.js";
import type { ColumnarEvents } from "./columnar-events.js";
import { WakeIndex } from "./wake-index.js";
import { QueueSampleIndex } from "./queue-samples.js";
import { ColumnarWorkerSpansBuilder, type ColumnarWorkerSpans } from "./columnar-worker-spans.js";
import type {
  BlockInPlaceGap,
  PollSpan,
  WorkerLane,
  WorkerSpansResult,
} from "../../../trace_analysis.js";

/** Keyed by worker id (stringified, as object keys always are). */
type ByWorker<T> = Record<string, T>;

const defaultMeta = { taskId: 0, spawnLocId: 0 as number | string | null, spawnLoc: null as string | null, schedulingDelay: undefined as number | undefined };

/** Sink for reconstructed spans. `schedWait` omitted (undefined) => the
 * trace-end park close, which the frozen path pushes WITHOUT a schedWait key. */
interface SpanEmitter {
  poll(w: number, start: number, end: number, taskId: number, spawnLocId: number | string | null, spawnLoc: string | null, openEnded: boolean, schedulingDelay?: number): void;
  park(w: number, start: number, end: number, schedWait?: number | null): void;
  active(w: number, start: number, end: number, ratio: number): void;
}

/** Builds the fat WorkerLane dict, byte-identical to the frozen output. */
class FatSpanEmitter implements SpanEmitter {
  readonly workerSpans: ByWorker<WorkerLane> = {};
  ensure(w: number): void {
    if (this.workerSpans[w] === undefined) this.workerSpans[w] = { polls: [], parks: [], actives: [], cpuSampleTimes: [] };
  }
  poll(w: number, start: number, end: number, taskId: number, spawnLocId: number | string | null, spawnLoc: string | null, openEnded: boolean, schedulingDelay?: number): void {
    const poll: PollSpan = {
      start,
      end,
      taskId,
      spawnLocId,
      spawnLoc,
      schedulingDelay,
    };
    if (openEnded) poll.openEnded = true;
    this.workerSpans[w]!.polls.push(poll);
  }
  park(w: number, start: number, end: number, schedWait?: number | null): void {
    // Omit the key entirely on the trace-end close, matching the frozen push.
    this.workerSpans[w]!.parks.push(schedWait === undefined ? { start, end } : { start, end, schedWait });
  }
  active(w: number, start: number, end: number, ratio: number): void {
    this.workerSpans[w]!.actives.push({ start, end, ratio });
  }
}

/** Builds the typed-array store directly - no fat span object ever exists. */
class StoreSpanEmitter implements SpanEmitter {
  private readonly b: ColumnarWorkerSpansBuilder;
  constructor(b: ColumnarWorkerSpansBuilder) {
    this.b = b;
  }
  poll(w: number, start: number, end: number, taskId: number, _spawnLocId: number | string | null, spawnLoc: string | null, openEnded: boolean, schedulingDelay?: number): void {
    this.b.pushPoll(w, start, end, taskId, spawnLoc, openEnded, schedulingDelay);
  }
  park(w: number, start: number, end: number, schedWait?: number | null): void {
    this.b.pushPark(w, start, end, schedWait ?? null);
  }
  active(w: number, start: number, end: number, ratio: number): void {
    this.b.pushActive(w, start, end, ratio);
  }
}

/** Everything buildWorkerSpans returns except `workerSpans` (which the caller
 * gets in whichever representation it asked for). */
interface SpanAggregates {
  perWorker: ByWorker<number[]>;
  queueSamples: { t: number; global: number }[];
  queueSampleIndex: QueueSampleIndex;
  maxLocalQueue: number;
  wakeIndex: WakeIndex;
}

/** The shared span state machine; emits polls/parks/actives through `emit`. */
/** Events between yields. A power of two, so the loops test it with a mask. */
const CHUNK_MASK = (1 << 18) - 1;

/** Run a chunked build straight through, for the synchronous callers. */
function drain<T>(g: Generator<number, T, void>): T {
  let r = g.next();
  while (!r.done) r = g.next();
  return r.value;
}

function* reconstructChunked(
  store: ColumnarEvents,
  workerIds: readonly number[],
  maxTs: number,
  blockInPlaceGaps: readonly BlockInPlaceGap[] | undefined,
  emit: SpanEmitter,
): Generator<number, SpanAggregates, void> {
  const openPoll: ByWorker<number | null> = {};
  const openPark: ByWorker<number | null> = {};
  const openUnpark: ByWorker<{ timestamp: number; cpuTime: number } | null> = {};
  const openPollMeta: ByWorker<{ taskId: number; spawnLocId: number | string | null; spawnLoc: string | null; schedulingDelay?: number | undefined }> = {};

  const gapsByW: ByWorker<BlockInPlaceGap[]> = {};
  if (blockInPlaceGaps && blockInPlaceGaps.length > 0) {
    for (const g of blockInPlaceGaps) (gapsByW[g.workerId] ??= []).push(g);
  }

  const queueSampleIndex = new QueueSampleIndex();
  let maxLocalQueue = 1;
  // Flat quads (ts, waker, woken, worker) folded into a CSR index below
  const wakeRows: number[] = [];

  for (const w of workerIds) queueSampleIndex.ensure(w);

  const eventType = store.eventType;
  const ts = store.ts;
  const workerId = store.workerId;
  const localQueue = store.localQueue;
  const cpuTime = store.cpuTime;
  const globalQueue = store.globalQueue;
  // Task-id columns are interned indices, decode inline (only wake rows and
  // poll starts need it, not every event).
  const taskIdx = store.taskIdx;
  const wakerIdx = store.wakerTaskIdx;
  const wokenIdx = store.wokenTaskIdx;
  const taskIds = store.taskIdList;
  const n = store.length;

  // Four passes over roughly n events each; `done` drives the progress the
  // loader reports while this runs in chunks (see reconstructChunked's callers).
  const totalWork = n * 4 || 1;
  let done = 0;

  // First pass: bucket event INDICES by worker; index wake events.
  const perWorker: ByWorker<number[]> = {};
  for (let i = 0; i < n; i++) {
    if ((i & CHUNK_MASK) === 0 && i > 0) yield (done + i) / totalWork;
    const et = eventType[i];
    if (et === EVT.WakeEvent) {
      const wi = wokenIdx[i]!;
      const woken = wi < 0 ? NaN : taskIds[wi]!;
      const target = workerId[i]!; // targetWorker === workerId for wake events
      const ki = wakerIdx[i]!;
      const waker = ki < 0 ? NaN : taskIds[ki]!;
      wakeRows.push(ts[i]!, waker, woken, target);
    } else if (et !== EVT.QueueSample) {
      (perWorker[workerId[i]!] ??= []).push(i);
    }
  }

  done += n;

  // Stable sort of indices by ts (JS sort is stable, so equal-ts events keep
  // their original event order, matching the frozen object sort). One sort is
  // atomic, so the yield can only land between workers.
  for (const key in perWorker) {
    perWorker[key]!.sort((a, b) => ts[a]! - ts[b]!);
    done += perWorker[key]!.length;
    yield done / totalWork;
  }
  const wakeIndex = WakeIndex.build(wakeRows.length / 4, (emit) => {
    for (let k = 0; k < wakeRows.length; k += 4) {
      emit(wakeRows[k]!, wakeRows[k + 1]!, wakeRows[k + 2]!, wakeRows[k + 3]!);
    }
  });

  let step = 0;
  for (const workerKey in perWorker) {
    const w = Number(workerKey);
    for (const i of perWorker[workerKey]!) {
      if ((++step & CHUNK_MASK) === 0) yield (done + step) / totalWork;
      const et = eventType[i];
      const t = ts[i]!;

      if (et === EVT.PollStart || et === EVT.WorkerPark || et === EVT.WorkerUnpark) {
        queueSampleIndex.push(w, t, localQueue[i]!);
        if (localQueue[i]! > maxLocalQueue) maxLocalQueue = localQueue[i]!;
      }

      if (et === EVT.PollStart) {
        if (openPoll[workerKey] != null) {
          const meta = openPollMeta[workerKey] || defaultMeta;
          emit.poll(w, openPoll[workerKey]!, t, meta.taskId, meta.spawnLocId, meta.spawnLoc, true, meta.schedulingDelay);
        }
        openPoll[workerKey] = t;
        const sl = store.spawnLocAt(i);
        const ti = taskIdx[i]!;
        openPollMeta[workerKey] = {
          taskId: ti < 0 ? 0 : taskIds[ti]!,
          spawnLocId: sl,
          spawnLoc: sl,
          schedulingDelay: store.schedulingDelayAt(i),
        };
      } else if (et === EVT.PollEnd) {
        if (openPoll[workerKey] != null) {
          const meta = openPollMeta[workerKey] || defaultMeta;
          emit.poll(w, openPoll[workerKey]!, t, meta.taskId, meta.spawnLocId, meta.spawnLoc, false, meta.schedulingDelay);
          openPoll[workerKey] = null;
        }
      } else if (et === EVT.WorkerPark) {
        if (openPoll[workerKey] != null) {
          const meta = openPollMeta[workerKey] || defaultMeta;
          emit.poll(w, openPoll[workerKey]!, t, meta.taskId, meta.spawnLocId, meta.spawnLoc, true, meta.schedulingDelay);
          openPoll[workerKey] = null;
        }
        openPark[workerKey] = t;
        const ou = openUnpark[workerKey];
        if (ou != null) {
          const activeStart = ou.timestamp;
          const activeEnd = t;
          const wGaps = gapsByW[workerKey];
          let crossesGap = false;
          if (wGaps) {
            for (const g of wGaps) {
              if (g.startNs >= activeEnd) break;
              if (g.endNs > activeStart) { crossesGap = true; break; }
            }
          }
          if (!crossesGap) {
            const wallDelta = activeEnd - activeStart;
            const cpuDelta = cpuTime[i]! - ou.cpuTime;
            const ratio = wallDelta > 0 ? Math.min(cpuDelta / wallDelta, 1.0) : 1.0;
            emit.active(w, activeStart, activeEnd, ratio);
          }
          openUnpark[workerKey] = null;
        }
      } else if (et === EVT.WorkerUnpark) {
        // A poll still open lost its PollEnd and park: keep it zero-length and
        // open-ended, as the frozen core does, so its wakes are not reused.
        if (openPoll[workerKey] != null) {
          const meta = openPollMeta[workerKey] || defaultMeta;
          const start = openPoll[workerKey]!;
          emit.poll(w, start, start, meta.taskId, meta.spawnLocId, meta.spawnLoc, true, meta.schedulingDelay);
          openPoll[workerKey] = null;
        }
        if (openPark[workerKey] != null) {
          emit.park(w, openPark[workerKey]!, t, store.schedWaitAt(i));
          openPark[workerKey] = null;
        }
        openUnpark[workerKey] = { timestamp: t, cpuTime: cpuTime[i]! };
      }
    }
  }

  // Close open park spans at trace end; open polls are discarded (see frozen).
  for (const w of workerIds) {
    if (openPark[w] != null) emit.park(w, openPark[w]!, maxTs);
  }

  done += step;

  // Global queue samples, in original event order (not per-worker sorted).
  const queueSamples: { t: number; global: number }[] = [];
  for (let i = 0; i < n; i++) {
    if ((i & CHUNK_MASK) === 0 && i > 0) yield (done + i) / totalWork;
    if (eventType[i] === EVT.QueueSample) queueSamples.push({ t: ts[i]!, global: globalQueue[i]! });
  }

  return { perWorker, queueSamples, queueSampleIndex, maxLocalQueue, wakeIndex };
}

function reconstruct(
  store: ColumnarEvents,
  workerIds: readonly number[],
  maxTs: number,
  blockInPlaceGaps: readonly BlockInPlaceGap[] | undefined,
  emit: SpanEmitter,
): SpanAggregates {
  return drain(reconstructChunked(store, workerIds, maxTs, blockInPlaceGaps, emit));
}

/** Fat-output path: field-for-field identical to the frozen buildWorkerSpans. */
export function buildWorkerSpansColumnar(
  store: ColumnarEvents,
  workerIds: readonly number[],
  maxTs: number,
  blockInPlaceGaps: readonly BlockInPlaceGap[] | undefined
): WorkerSpansResult {
  const emit = new FatSpanEmitter();
  for (const w of workerIds) emit.ensure(w);
  const agg = reconstruct(store, workerIds, maxTs, blockInPlaceGaps, emit);
  let maps: ReturnType<WakeIndex["toRecordMaps"]> | undefined;
  let queueMap: ReturnType<QueueSampleIndex["toRecordMap"]> | undefined;
  return {
    workerSpans: emit.workerSpans,
    // The ONE field that is not frozen-identical: index buckets, not event
    // objects (see the header). No consumer reads it, so the divergence stays
    // confined to this field instead of blanking the whole result's type.
    perWorker: agg.perWorker as unknown as WorkerSpansResult["perWorker"],
    queueSamples: agg.queueSamples,
    get workerQueueSamples() {
      return (queueMap ??= agg.queueSampleIndex.toRecordMap());
    },
    maxLocalQueue: agg.maxLocalQueue,
    // Lazy: the callers here (exact-mode flamegraph) read only the spans.
    get wakesByTask() {
      return (maps ??= agg.wakeIndex.toRecordMaps()).byTask;
    },
    get wakesByWorker() {
      return (maps ??= agg.wakeIndex.toRecordMaps()).byWorker;
    },
  };
}

/** Result of the store path: the typed-array store plus the non-span
 * aggregates (queue samples, wake indices) buildWorkerSpans also produces. */
export interface WorkerSpansStoreResult {
  store: ColumnarWorkerSpans;
  queueSamples: { t: number; global: number }[];
  queueSampleIndex: QueueSampleIndex;
  maxLocalQueue: number;
  wakeIndex: WakeIndex;
}

/**
 * Store-output path: builds a ColumnarWorkerSpans DIRECTLY (no fat span objects,
 * ~160 MB typed columns vs ~1.9 GB objects for a 13M-event trace). The span
 * data is identical to buildWorkerSpansColumnar's fat output (same state
 * machine), just materialized as columns. cpuSampleTimes / cpu-sched samples are
 * filled afterward by store.attachCpuSamples.
 */
export function* buildWorkerSpansColumnarStoreChunked(
  store: ColumnarEvents,
  workerIds: readonly number[],
  maxTs: number,
  blockInPlaceGaps: readonly BlockInPlaceGap[] | undefined
): Generator<number, WorkerSpansStoreResult, void> {
  const builder = new ColumnarWorkerSpansBuilder(workerIds);
  const agg = yield* reconstructChunked(
    store, workerIds, maxTs, blockInPlaceGaps, new StoreSpanEmitter(builder),
  );
  return {
    store: builder.finish(),
    queueSamples: agg.queueSamples,
    queueSampleIndex: agg.queueSampleIndex,
    maxLocalQueue: agg.maxLocalQueue,
    wakeIndex: agg.wakeIndex,
  };
}

export function buildWorkerSpansColumnarStore(
  store: ColumnarEvents,
  workerIds: readonly number[],
  maxTs: number,
  blockInPlaceGaps: readonly BlockInPlaceGap[] | undefined
): WorkerSpansStoreResult {
  return drain(
    buildWorkerSpansColumnarStoreChunked(store, workerIds, maxTs, blockInPlaceGaps),
  );
}
