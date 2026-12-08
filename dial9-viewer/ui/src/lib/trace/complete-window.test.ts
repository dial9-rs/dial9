// Wake->poll pairing on a synthetic file sealed incomplete: a wake explains only
// the first poll of its task that starts after it, and no readiness is inferred
// outside the span in which every worker's events are present. The fat core
// (trace_analysis.js) and the columnar store must agree.

import { describe, expect, it } from "vitest";
import { EVENT_TYPES, deriveCompleteWindow } from "../../../trace_parser.js";
import {
  buildWorkerSpans,
  computePollWakes,
  computeSchedulingDelays,
  filterPointsOfInterest,
} from "./index.js";
import { ColumnarWorkerSpans } from "./columnar-worker-spans.js";
import { WakeIndex } from "./wake-index.js";
import type { TraceEvent } from "../../../trace_parser.js";

const US = 1_000;
const WORKERS = [0, 1];

const poll = (workerId: number, taskId: number, startUs: number, durUs = 10): TraceEvent[] =>
  [
    { eventType: EVENT_TYPES.PollStart, timestamp: startUs * US, workerId, taskId, spawnLocId: null, spawnLoc: null, localQueue: 0 },
    { eventType: EVENT_TYPES.PollEnd, timestamp: (startUs + durUs) * US, workerId },
  ] as unknown as TraceEvent[];
const wake = (wokenTaskId: number, atUs: number): TraceEvent =>
  ({ eventType: EVENT_TYPES.WakeEvent, timestamp: atUs * US, wakerTaskId: 1, wokenTaskId, targetWorker: 0 }) as unknown as TraceEvent;

// Worker 1's stream stops at +500us (the rest is in the next file); worker 0
// runs on to +2010us. Task 7:
//   wake +200 -> poll +205 on w1      genuine 5us
//   poll +400 on w0, no wake          its wake was lost: the +200 wake is consumed
//   wake +700 -> poll +1000 on w0     past the cut: its poll may be on w1, unseen
// Task 9 is spawned at +50us, before worker 1's first event.
const EVENTS: TraceEvent[] = [
  ...poll(0, 1, 100),
  ...poll(1, 2, 100),
  ...poll(0, 9, 150),
  wake(7, 200),
  ...poll(1, 7, 205),
  ...poll(0, 7, 400),
  ...poll(1, 2, 490),
  wake(7, 700),
  ...poll(0, 7, 1000),
  ...poll(0, 1, 2000),
].sort((a, b) => a.timestamp - b.timestamp);
const SPAWNS = new Map([[9, 50 * US]]);
const WINDOW = { start: 100 * US, end: 500 * US };

function spans() {
  const r = buildWorkerSpans(EVENTS, WORKERS, 2010 * US);
  return { ws: r.workerSpans, wakesByTask: r.wakesByTask };
}

describe("deriveCompleteWindow", () => {
  it("is null when nothing says events are missing", () => {
    expect(deriveCompleteWindow(EVENTS, false)).toBeNull();
  });

  it("spans from the latest first to the earliest last per-worker event", () => {
    expect(deriveCompleteWindow(EVENTS, true)).toEqual(WINDOW);
  });

  it("reads columnar events the same way", () => {
    const n = EVENTS.length;
    const columnar = {
      length: n,
      eventType: Uint8Array.from(EVENTS, (e) => e.eventType),
      ts: Float64Array.from(EVENTS, (e) => e.timestamp),
      workerId: Float64Array.from(EVENTS, (e) => (e as { workerId?: number }).workerId ?? -1),
    };
    expect(deriveCompleteWindow(columnar, true)).toEqual(WINDOW);
  });

  it("ignores events that carry no worker stream", () => {
    const early = [wake(7, 1), ...EVENTS];
    expect(deriveCompleteWindow(early, true)).toEqual(WINDOW);
  });

  it("is empty (start > end) when no instant has every worker", () => {
    const w = deriveCompleteWindow([...poll(0, 1, 100), ...poll(1, 2, 300)], true)!;
    expect(w.start).toBeGreaterThan(w.end);
  });
});

describe("computeSchedulingDelays", () => {
  const delaysOf = (opts?: { completeWindow: typeof WINDOW }) => {
    const { ws, wakesByTask } = spans();
    return computeSchedulingDelays(ws, WORKERS, wakesByTask, opts)
      .filter((d) => d.taskId === 7)
      .map((d) => [d.pollTime / US, d.delay / US]);
  };

  it("pairs a wake only with the first poll after it", () => {
    // Before the fix the +400 poll reported the consumed +200 wake (200us).
    expect(delaysOf()).toEqual([[205, 5], [1000, 300]]);
  });

  it("drops inferred delays outside the complete window", () => {
    expect(delaysOf({ completeWindow: WINDOW })).toEqual([[205, 5]]);
  });

  it("matches the columnar store", () => {
    const { ws, wakesByTask } = spans();
    const store = ColumnarWorkerSpans.fromWorkerSpans(ws as never);
    for (const completeWindow of [null, WINDOW]) {
      const fat = computeSchedulingDelays(ws, WORKERS, wakesByTask, { completeWindow });
      const col = [...store.schedulingDelays(WORKERS, WakeIndex.fromRecords(wakesByTask), completeWindow)];
      const row = (d: { wakeTime: number; pollTime: number; delay: number; taskId: number; worker: number }) =>
        [d.wakeTime, d.pollTime, d.delay, d.taskId, d.worker];
      expect(col.map(row)).toEqual(fat.map(row));
    }
  });
});

describe("computePollWakes", () => {
  const polls = [205, 400, 1000].map((s) => ({ start: s * US, end: (s + 10) * US }));
  const wakes = [{ timestamp: 200 * US, wakerTaskId: 1 }, { timestamp: 700 * US, wakerTaskId: 1 }];
  const matched = (opts?: { completeWindow: typeof WINDOW }) =>
    computePollWakes(polls, wakes as never, opts).map((m) => (m ? m.effectiveWake / US : null));

  it("leaves a poll whose latest wake was consumed unmatched", () => {
    expect(matched()).toEqual([200, null, 700]);
  });

  it("leaves pairings outside the complete window unmatched", () => {
    expect(matched({ completeWindow: WINDOW })).toEqual([200, null, null]);
  });
});

describe("spawn-delay points of interest", () => {
  const poiOpts = { taskSpawnTimes: SPAWNS, spawnDelayThresholdUs: 1 };

  it("drops a spawn before every worker is observed (fat and columnar)", () => {
    const { ws } = spans();
    const store = ColumnarWorkerSpans.fromWorkerSpans(ws as never);
    const count = (completeWindow: typeof WINDOW | null) => {
      const opts = { ...poiOpts, completeWindow };
      const fat = filterPointsOfInterest("spawn-delay", ws, WORKERS, [], opts);
      const col = store.pointsOfInterest("spawn-delay", WORKERS, [], opts);
      expect(col.length).toBe(fat.length);
      return fat.length;
    };
    expect(count(null)).toBe(1);
    expect(count(WINDOW)).toBe(0);
  });
});
