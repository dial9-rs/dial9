// Wake->poll pairing on a synthetic file sealed incomplete: a wake explains only
// the first poll of its task that starts after it, and no readiness is inferred
// outside the span in which every worker's events are present. The fat core
// (trace_analysis.js) and the columnar store must agree.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
import { describe, expect, it } from "vitest";
import { EVENT_TYPES, deriveCompleteWindow, parseOne, parseTraceStream } from "../../../trace_parser.js";
import {
  buildWorkerSpans,
  computePollWakes,
  computeSchedulingDelays,
  filterPointsOfInterest,
} from "./index.js";
import { ColumnarWorkerSpans } from "./columnar-worker-spans.js";
import { WakeIndex } from "./wake-index.js";
import { ColumnarEvents } from "./columnar-events.js";
import { buildWorkerSpansColumnarStore } from "./worker-spans-columnar.js";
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

  it("ignores the BLOCKING/UNKNOWN worker sentinels", () => {
    const sentinels = [255, 254].map(
      (workerId) => ({ eventType: EVENT_TYPES.PollEnd, timestamp: 300 * US, workerId }) as unknown as TraceEvent,
    );
    // Counted as workers, each would pin both bounds to +300us.
    expect(deriveCompleteWindow([...EVENTS, ...sentinels], true)).toEqual(WINDOW);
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

  it("bounds only the ragged edge", () => {
    expect(deriveCompleteWindow(EVENTS, { head: false, tail: true })).toEqual({ start: -Number.MAX_VALUE, end: WINDOW.end });
    expect(deriveCompleteWindow(EVENTS, { head: true, tail: false })).toEqual({ start: WINDOW.start, end: Number.MAX_VALUE });
    expect(deriveCompleteWindow(EVENTS, { head: false, tail: false })).toBeNull();
  });

  it("starts the head at the file's open when a worker was parked across it", () => {
    // Worker 1's first event is at +300us, but every event after the file
    // opened (+80us) is in this file, so worker 1 was parked, not cut.
    const late = [...poll(0, 1, 100), ...poll(1, 2, 300), ...poll(0, 1, 400), ...poll(1, 2, 400)];
    expect(deriveCompleteWindow(late, true)!.start).toBe(300 * US);
    expect(deriveCompleteWindow(late, true, 80 * US)!.start).toBe(80 * US);
    // An open after the latest first event cannot narrow the window.
    expect(deriveCompleteWindow(late, true, 350 * US)!.start).toBe(300 * US);
  });

  describe("with the writer's runtime worker list", () => {
    // Only worker 0 is seen; the writer listed workers 0 and 1. Worker 1's
    // whole buffer can be in the next file, so its polls can be anywhere.
    const onlyW0 = EVENTS.filter((e) => (e as { workerId?: number }).workerId !== 1);

    it("leaves no window at a ragged tail when a listed worker has no events", () => {
      const w = deriveCompleteWindow(onlyW0, { head: false, tail: true }, null, [[0, 1]])!;
      expect(w.end).toBe(-Number.MAX_VALUE);
    });

    it("falls back to the file's open at a ragged head, or to nothing without it", () => {
      expect(deriveCompleteWindow(onlyW0, { head: true, tail: false }, 80 * US, [[0, 1]])!.start).toBe(80 * US);
      expect(deriveCompleteWindow(onlyW0, { head: true, tail: false }, null, [[0, 1]])!.start).toBe(Number.MAX_VALUE);
    });

    it("changes nothing when every listed worker is seen, or for the sentinels", () => {
      expect(deriveCompleteWindow(EVENTS, true, null, [[0, 1, 254, 255]])).toEqual(WINDOW);
      expect(deriveCompleteWindow(EVENTS, false, null, [[0, 1, 2]])).toBeNull();
    });

    it("counts a worker seen before a time filter as present", () => {
      // Under Set Range, worker 1 may simply be parked through the range.
      const streams = new Map<number, [number, number]>([
        [0, [100 * US, 2010 * US]],
        [1, [100 * US, 3000 * US]],
      ]);
      const w = deriveCompleteWindow(onlyW0, { head: false, tail: true }, null, [[0, 1]], streams)!;
      expect(w.end).toBe(2010 * US);
    });

    it("ignores a listed runtime with no worker here, like a dropped one the writer still lists", () => {
      // Its tasks are polled only by its own workers, so none of them is here.
      const tail = { head: false, tail: true };
      expect(deriveCompleteWindow(onlyW0, tail, null, [[0], [1]])!.end).toBe(2010 * US);
      expect(deriveCompleteWindow(onlyW0, tail, null, [[0, 1]])!.end).toBe(-Number.MAX_VALUE);
    });

    it("drops the wakes whose polls may be on the unseen worker (fat and columnar)", () => {
      const r = buildWorkerSpans(onlyW0, [0], 2010 * US);
      const store = ColumnarWorkerSpans.fromWorkerSpans(r.workerSpans as never);
      const both = (completeWindow: { start: number; end: number } | null) => {
        const fat = computeSchedulingDelays(r.workerSpans, [0], r.wakesByTask, { completeWindow });
        const col = [...store.schedulingDelays([0], WakeIndex.fromRecords(r.wakesByTask), completeWindow)];
        expect(col.map((d) => [d.pollTime, d.delay])).toEqual(fat.map((d) => [d.pollTime, d.delay]));
        return fat.filter((d) => d.taskId === 7).map((d) => [d.pollTime / US, d.delay / US]);
      };
      // Without worker 1's list entry, its consuming poll at +205 is unseen
      // and both of task 7's polls get a wake that is not theirs.
      const seenOnly = deriveCompleteWindow(onlyW0, { head: false, tail: true }, null, null);
      expect(both(seenOnly)).toEqual([[400, 200], [1000, 300]]);
      expect(both(deriveCompleteWindow(onlyW0, { head: false, tail: true }, null, [[0, 1]]))).toEqual([]);
    });
  });
});

describe("a poll cut at the load's head", () => {
  // Task 7 is polled on w0 from +1000us to +5000us and woken at +1100us
  // during that poll, so its next poll at +5010us waited 10us. The load starts
  // at +1050us (a Set Range, or a file opened then), so the PollStart is not
  // here and the wake looks idle: 3910us would be reported. Tasks 11 (woken
  // +1200us, polled +1300us) and 9 (+5100us, +5200us) are clear of the cut
  // poll's end and keep their 100us.
  const pollEnd = (workerId: number, atUs: number) =>
    ({ eventType: EVENT_TYPES.PollEnd, timestamp: atUs * US, workerId }) as unknown as TraceEvent;
  const CUT: TraceEvent[] = [
    ...poll(1, 2, 1060),
    wake(7, 1100),
    wake(11, 1200),
    ...poll(1, 11, 1300),
    pollEnd(0, 5000),
    ...poll(0, 7, 5010),
    wake(9, 5100),
    ...poll(1, 9, 5200),
    ...poll(1, 2, 6000),
  ].sort((a, b) => a.timestamp - b.timestamp);
  const cuts = [5000 * US];

  it("lists the orphan PollEnd as a cut, on a complete load too", () => {
    expect(deriveCompleteWindow(CUT, false)).toEqual({ start: -Number.MAX_VALUE, end: Number.MAX_VALUE, cutPollEnds: cuts });
    // The file's open still bounds a ragged head; the cut is kept.
    expect(deriveCompleteWindow(CUT, { head: true, tail: false }, 1050 * US)).toEqual({
      start: 1050 * US,
      end: Number.MAX_VALUE,
      cutPollEnds: cuts,
    });
  });

  it("drops only the wake that may have landed in the cut poll (fat, columnar, inspector)", () => {
    const r = buildWorkerSpans(CUT, WORKERS, 6010 * US);
    const store = ColumnarWorkerSpans.fromWorkerSpans(r.workerSpans as never);
    const delays = (completeWindow: { start: number; end: number } | null) => {
      const fat = computeSchedulingDelays(r.workerSpans, WORKERS, r.wakesByTask, { completeWindow });
      const col = [...store.schedulingDelays(WORKERS, WakeIndex.fromRecords(r.wakesByTask), completeWindow)];
      expect(col.map((d) => [d.pollTime, d.delay])).toEqual(fat.map((d) => [d.pollTime, d.delay]));
      return fat.filter((d) => d.taskId !== 2).map((d) => [d.taskId, d.pollTime / US, d.delay / US]);
    };
    expect(delays(null)).toEqual([[7, 5010, 3910], [11, 1300, 100], [9, 5200, 100]]);
    const completeWindow = deriveCompleteWindow(CUT, false);
    expect(delays(completeWindow)).toEqual([[11, 1300, 100], [9, 5200, 100]]);
    const polls7 = r.workerSpans[0]!.polls.filter((p) => p.taskId === 7);
    expect(computePollWakes(polls7, r.wakesByTask[7], { completeWindow })).toEqual([null]);
  });
});

describe("a poll closed without its own PollEnd", () => {
  // block_in_place: task 7's poll starts on w0 at +1000us; the replacement
  // thread polls task 3 on w0 at +1020us, closing 7's poll there (openEnded).
  // Task 7 is still running: it is woken at +1100us, its PollEnd lands on the
  // UNKNOWN sentinel at +5000us, and its next poll is at +5010us.
  const pollEnd = (workerId: number, atUs: number) =>
    ({ eventType: EVENT_TYPES.PollEnd, timestamp: atUs * US, workerId }) as unknown as TraceEvent;
  const start = (workerId: number, taskId: number, atUs: number) =>
    poll(workerId, taskId, atUs)[0]!;
  const HANDOFF: TraceEvent[] = [
    start(0, 7, 1000),
    ...poll(0, 3, 1020),
    wake(7, 1100),
    pollEnd(255, 5000),
    ...poll(0, 7, 5010),
    ...poll(1, 2, 1000),
    ...poll(1, 2, 6000),
  ].sort((a, b) => a.timestamp - b.timestamp);

  it("infers no wake for the next poll of its task (fat, columnar, inspector)", () => {
    const r = buildWorkerSpans(HANDOFF, WORKERS, 6010 * US);
    const polls7 = r.workerSpans[0]!.polls.filter((p) => p.taskId === 7);
    expect(polls7.map((p) => [p.start / US, !!p.openEnded])).toEqual([[1000, true], [5010, false]]);
    const fat = computeSchedulingDelays(r.workerSpans, WORKERS, r.wakesByTask);
    expect(fat.filter((d) => d.taskId === 7)).toEqual([]);
    const store = ColumnarWorkerSpans.fromWorkerSpans(r.workerSpans as never);
    const col = [...store.schedulingDelays(WORKERS, WakeIndex.fromRecords(r.wakesByTask))];
    expect(col.filter((d) => d.taskId === 7)).toEqual([]);
    expect(computePollWakes(polls7, r.wakesByTask[7])).toEqual([null, null]);
  });

  it("keeps a poll whose PollEnd and park were lost, so its wake is not reused", () => {
    // Task 7 is woken at +100us and polled on w0 at +105us; w0's PollEnd and
    // park are lost (an Unpark at +500us proves it was parked). Its next poll,
    // at +1000us on w1, has no wake of its own: 900us would be reported.
    const unpark = (workerId: number, atUs: number) =>
      ({ eventType: EVENT_TYPES.WorkerUnpark, timestamp: atUs * US, workerId, cpuTime: 0, schedWait: 0, localQueue: 0 }) as unknown as TraceEvent;
    const LOST: TraceEvent[] = [
      wake(7, 100),
      start(0, 7, 105),
      unpark(0, 500),
      ...poll(1, 7, 1000),
    ].sort((a, b) => a.timestamp - b.timestamp);
    const r = buildWorkerSpans(LOST, WORKERS, 1010 * US);
    expect(r.workerSpans[0]!.polls.map((p) => [p.start / US, p.end / US, !!p.openEnded])).toEqual([[105, 105, true]]);
    // The wake explains the lost poll (5us), not the one at +1000us.
    const row = (d: { pollTime: number; delay: number }) => [d.pollTime / US, d.delay / US];
    expect(computeSchedulingDelays(r.workerSpans, WORKERS, r.wakesByTask).map(row)).toEqual([[105, 5]]);
    const store = ColumnarWorkerSpans.fromWorkerSpans(r.workerSpans as never);
    expect([...store.schedulingDelays(WORKERS, WakeIndex.fromRecords(r.wakesByTask))].map(row)).toEqual([[105, 5]]);
    // The columnar builder reconstructs the same zero-length poll from raw events.
    const events = new ColumnarEvents();
    for (const e of LOST) events.push(e as never);
    const direct = buildWorkerSpansColumnarStore(events as never, WORKERS, 1010 * US, undefined);
    expect(direct.store.pollAt(0, 0)).toMatchObject({ start: 105 * US, end: 105 * US, openEnded: true });
    expect([...direct.store.schedulingDelays(WORKERS, direct.wakeIndex)].map(row)).toEqual([[105, 5]]);
  });
});

describe("a trace cut mid-frame", () => {
  const raw = (() => {
    const b = readFileSync(fileURLToPath(new URL("../../../public/demo-trace.bin", import.meta.url)));
    return b[0] === 0x1f && b[1] === 0x8b ? new Uint8Array(gunzipSync(b)) : new Uint8Array(b);
  })();
  const cut = raw.slice(0, raw.length - 3);
  async function* chunks(bytes: Uint8Array) {
    for (let i = 0; i < bytes.length; i += 64 * 1024) yield bytes.slice(i, i + 64 * 1024);
  }

  it("is complete when whole", async () => {
    expect((await parseOne(raw)).completeWindow).toBeNull();
  });

  it("has a ragged tail when parsed from one buffer", async () => {
    const w = (await parseOne(cut)).completeWindow!;
    expect(w.start).toBe(-Number.MAX_VALUE);
    expect(w.end).toBeLessThan(Number.MAX_VALUE);
  });

  it("has a ragged head too when no seal record survives", async () => {
    // This fixture predates seal records, so the cut leaves no verdict at all.
    const unsealed = new Uint8Array(
      gunzipSync(readFileSync(fileURLToPath(new URL("../../../test-traces/block_in_place.bin", import.meta.url)))),
    );
    expect((await parseOne(unsealed)).completeWindow).toBeNull();
    const w = (await parseOne(unsealed.slice(0, unsealed.length - 3))).completeWindow!;
    expect(w.start).toBeGreaterThan(-Number.MAX_VALUE);
    expect(w.end).toBeLessThan(Number.MAX_VALUE);
  });

  it("starts at the range start under Set Range, where spawns before it lost their first poll", async () => {
    const whole = await parseOne(raw);
    const startTime = whole.minTs! + (whole.maxTs! - whole.minTs!) / 2;
    const ranged = await parseOne(raw, { startTime, endTime: whole.maxTs! });
    expect(ranged.completeWindow).toEqual({ start: startTime, end: Number.MAX_VALUE });

    const workerIds = [...new Set(ranged.events.map((e) => e.workerId))].filter((w) => w < 254);
    const { workerSpans } = buildWorkerSpans(ranged.events, workerIds, ranged.maxTs!);
    const spawnPoints = (completeWindow: NonNullable<typeof ranged.completeWindow> | null) =>
      filterPointsOfInterest("spawn-delay", workerSpans, workerIds, [], {
        taskSpawnTimes: ranged.taskSpawnTimes,
        completeWindow,
      });
    // The fixture has tasks spawned before the range and polled inside it.
    expect(spawnPoints(null).some((p) => p.time < startTime)).toBe(true);
    expect(spawnPoints(ranged.completeWindow ?? null).every((p) => p.time >= startTime)).toBe(true);
  });

  it("keeps the load's ragged tail under Set Range, not the range's", async () => {
    // The range's own last events are not an edge of the load.
    const full = await parseOne(cut);
    const span = full.maxTs! - full.minTs!;
    const startTime = full.minTs! + span * 0.4;
    const endTime = full.minTs! + span * 0.41;
    const ranged = await parseOne(cut, { startTime, endTime });
    expect(full.completeWindow!.end).toBeGreaterThan(endTime);
    expect(ranged.completeWindow).toMatchObject({ start: startTime, end: full.completeWindow!.end });
  });

  it("has the same ragged tail when streamed", async () => {
    const whole = (await parseOne(cut)).completeWindow;
    expect((await parseTraceStream(chunks(cut))).completeWindow).toEqual(whole);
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

  it("lets only a strictly earlier poll consume the wake, like computeSchedulingDelays", () => {
    const dup = [205, 205].map((s) => ({ start: s * US, end: (s + 10) * US }));
    expect(computePollWakes(dup, wakes as never).map((m) => (m ? m.effectiveWake / US : null))).toEqual([200, 200]);
  });
});

describe("a wake at exactly a poll's start", () => {
  // Task 5: wake +200 at the start of its +200 poll, so it lands within that
  // poll and explains the +400 one, measured from the +200 poll's end. The +200
  // poll's own wake is the earlier unconsumed one at +150.
  const TIE: TraceEvent[] = [
    wake(5, 150),
    wake(5, 200),
    ...poll(0, 5, 200),
    ...poll(0, 5, 400),
    ...poll(1, 2, 100),
    ...poll(1, 2, 500),
  ].sort((a, b) => a.timestamp - b.timestamp);

  it("explains the next poll only (fat and columnar)", () => {
    const r = buildWorkerSpans(TIE, WORKERS, 600 * US);
    const fat = computeSchedulingDelays(r.workerSpans, WORKERS, r.wakesByTask)
      .filter((d) => d.taskId === 5)
      .map((d) => [d.wakeTime / US, d.pollTime / US]);
    // Before the fix the +200 poll took the +200 wake (zero, not listed) and so
    // never saw its own +150 wake.
    expect(fat).toEqual([[150, 200], [210, 400]]);
    const store = ColumnarWorkerSpans.fromWorkerSpans(r.workerSpans as never);
    const col = [...store.schedulingDelays(WORKERS, WakeIndex.fromRecords(r.wakesByTask))]
      .filter((d) => d.taskId === 5)
      .map((d) => [d.wakeTime / US, d.pollTime / US]);
    expect(col).toEqual(fat);
  });

  it("is not also given to the poll starting at it by computePollWakes", () => {
    const polls = [200, 400].map((s) => ({ start: s * US, end: (s + 10) * US }));
    const wakes = [{ timestamp: 200 * US, wakerTaskId: 1 }];
    // Before the fix both polls reported the +200 wake.
    expect(computePollWakes(polls, wakes as never).map((m) => (m ? m.effectiveWake / US : null))).toEqual([null, 210]);
  });
});

describe("a measured delay on the first visible poll", () => {
  // Task 11 is spawned at +50us, before the window, and its first visible poll
  // at +300us carries a Tokio-measured 40us scheduling delay. spawn-delay
  // cannot list it (the spawn is outside the window), so wake-delay must.
  const MEASURED: TraceEvent[] = [
    ...EVENTS,
    { eventType: EVENT_TYPES.PollStart, timestamp: 300 * US, workerId: 0, taskId: 11, spawnLocId: null, spawnLoc: null, localQueue: 0, schedulingDelay: 40 * US } as unknown as TraceEvent,
    { eventType: EVENT_TYPES.PollEnd, timestamp: 310 * US, workerId: 0 } as unknown as TraceEvent,
  ].sort((a, b) => a.timestamp - b.timestamp);
  const spawns = new Map([...SPAWNS, [11, 50 * US]]);

  const listed = (completeWindow: typeof WINDOW | null) => {
    const r = buildWorkerSpans(MEASURED, WORKERS, 2010 * US);
    const sd = computeSchedulingDelays(r.workerSpans, WORKERS, r.wakesByTask, { completeWindow });
    const opts = { taskSpawnTimes: spawns, spawnDelayThresholdUs: 1, completeWindow };
    const fat = (type: "wake-delay" | "spawn-delay") =>
      filterPointsOfInterest(type, r.workerSpans, WORKERS, sd, opts).filter((p) => p.span.taskId === 11).length;
    const store = ColumnarWorkerSpans.fromWorkerSpans(r.workerSpans as never);
    const colSd = store.schedulingDelays(WORKERS, WakeIndex.fromRecords(r.wakesByTask), completeWindow);
    const col = (type: "wake-delay" | "spawn-delay") =>
      store.pointsOfInterest(type, WORKERS, colSd as never, opts).filter((p) => p.span.taskId === 11).length;
    return { wake: [fat("wake-delay"), col("wake-delay")], spawn: [fat("spawn-delay"), col("spawn-delay")] };
  };

  it("is listed once, as a spawn delay, on a complete trace", () => {
    expect(listed(null)).toEqual({ wake: [0, 0], spawn: [1, 1] });
  });

  it("is still listed, as a wake delay, when the spawn is outside the window", () => {
    expect(listed(WINDOW)).toEqual({ wake: [1, 1], spawn: [0, 0] });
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
