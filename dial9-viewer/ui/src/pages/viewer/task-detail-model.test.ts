// Tests for the task-detail track's pure model - the behavioral checks that do
// NOT need a browser: the selection-keyed collection numbers, the waker-label
// resolution, and the per-frame render geometry (delay bands, lifespan, poll
// bars / coverage, idle gaps) with its status + waker hit regions. Poll/wake
// records are built synthetically; one case drives computePollWakes through
// computeTaskDetailData.

import { WakeIndex } from "../../lib/trace/wake-index.js";
import { describe, it, expect } from "vitest";
import { formatHumanDuration } from "../../lib/trace/index.js";
import type {
  ParsedTrace,
  PollSpan,
  TaskDump,
  TaskWake,
} from "../../lib/trace/index.js";
import {
  buildTaskDetailRenderModel,
  computeTaskDetailData,
  EMPTY_TASK_DETAIL_DATA,
  firstVisibleByEnd,
  formatTaskDetailSummary,
  hitRegionAt,
  spawnLocLabel,
  spawnLocLink,
  statusTextAt,
  wakeRegionAt,
  wakerLabelFor,
  BAND_TOP,
  BAND_H,
  type PollWakeInfo,
  type TaskDetailData,
  type TaskPollSource,
} from "./task-detail-model.js";

// ── Synthetic builders ───────────────────────────────────────────────────

function poll(start: number, end: number, taskId: number, spawnLocId = "loc"): PollSpan {
  return { start, end, taskId, spawnLocId, spawnLoc: null };
}

function wake(timestamp: number, wakerTaskId: number, targetWorker = 0): TaskWake {
  return { timestamp, wakerTaskId, targetWorker };
}

function source(o: {
  workerIds: number[];
  pollsByWorker: Record<number, PollSpan[]>;
  wakesByTask?: Record<number, TaskWake[]>;
}): TaskPollSource {
  const workerSpans: TaskPollSource["workerSpans"] = {};
  for (const [w, polls] of Object.entries(o.pollsByWorker)) {
    workerSpans[Number(w)] = {
      polls,
      parks: [],
      actives: [],
      cpuSampleTimes: [],
    };
  }
  return {
    workerIds: o.workerIds,
    workerSpans,
    wakeIndex: WakeIndex.fromRecords(o.wakesByTask ?? {}),
  };
}

/** A ParsedTrace stub carrying only the task maps computeTaskDetailData reads. */
function fakeTrace(o: {
  spawnLocations?: Record<string, string>;
  taskSpawnLocs?: Record<number, string | null>;
  taskSpawnTimes?: Record<number, number>;
  taskTerminateTimes?: Record<number, number>;
  taskInstrumented?: Record<number, boolean>;
  taskDumps?: Record<number, TaskDump[]>;
}): ParsedTrace {
  const toMap = <V>(r: Record<string | number, V> | undefined): Map<number, V> =>
    new Map(Object.entries(r ?? {}).map(([k, v]) => [Number(k), v]));
  return {
    spawnLocations: new Map(Object.entries(o.spawnLocations ?? {})),
    taskSpawnLocs: toMap(o.taskSpawnLocs),
    taskSpawnTimes: toMap(o.taskSpawnTimes),
    taskTerminateTimes: toMap(o.taskTerminateTimes),
    taskInstrumented: toMap(o.taskInstrumented),
    taskDumps: toMap(o.taskDumps),
  } as unknown as ParsedTrace;
}

// ── computeTaskDetailData - the collection numbers ────────────────────────

describe("computeTaskDetailData", () => {
  it("collects a task's polls across workers, sorted, with the exact counts", () => {
    const src = source({
      workerIds: [0, 1],
      pollsByWorker: {
        0: [poll(500, 600, 42), poll(100, 200, 42)],
        1: [poll(300, 400, 42), poll(1000, 1100, 7)],
      },
      wakesByTask: { 42: [wake(50, 5), wake(250, 5)] },
    });
    const trace = fakeTrace({
      spawnLocations: { loc: "src/foo/bar.rs:12" },
      // A real parse fills taskSpawnLocs from every poll's spawn_loc, so a
      // fixture that sets only the poll's spawnLocId is not a shape the
      // parser can emit.
      taskSpawnLocs: { 42: "loc" },
      taskSpawnTimes: { 42: 40 },
      taskTerminateTimes: { 42: 700 },
      taskInstrumented: { 42: true },
    });

    const data = computeTaskDetailData(src, trace, 42);
    // Polls are gathered across BOTH workers and sorted by start; the task-7
    // poll on worker 1 is excluded.
    expect(data.polls.map((p) => p.start)).toEqual([100, 300, 500]);
    expect(data.pollCount).toBe(3);
    expect(data.wakeCount).toBe(2);
    expect(data.spawnLocation).toBe("src/foo/bar.rs:12");
    expect(data.spawnTs).toBe(40);
    expect(data.terminateTs).toBe(700);
    expect(data.hasTerminate).toBe(true);
    expect(data.lifetimeNs).toBe(660);
    expect(data.isInstrumented).toBe(true);
    expect(data.workerIdCount).toBe(2);
    expect(data.hasPolls).toBe(true);
  });

  it("skips wake matching when every poll has a direct delay", () => {
    const measured = {
      ...poll(100, 200, 42),
      schedulingDelay: 25,
    };
    const data = computeTaskDetailData(
      source({
        workerIds: [0],
        pollsByWorker: { 0: [measured] },
        wakesByTask: { 42: [wake(50, 5)] },
      }),
      fakeTrace({}),
      42,
    );

    expect(data.wakeCount).toBe(1);
    expect(data.pollWakes).toEqual([null]);
  });

  it("returns EMPTY when nothing is selected or the task has no polls", () => {
    const src = source({ workerIds: [0], pollsByWorker: { 0: [poll(0, 1, 9)] } });
    const trace = fakeTrace({});
    expect(computeTaskDetailData(src, trace, null)).toBe(EMPTY_TASK_DETAIL_DATA);
    expect(computeTaskDetailData(src, null, 9)).toBe(EMPTY_TASK_DETAIL_DATA);
    // A selected task with no matching polls hides the track.
    expect(computeTaskDetailData(src, trace, 999)).toBe(EMPTY_TASK_DETAIL_DATA);
  });

  it("omits lifetime + completion when the task never terminated", () => {
    const src = source({ workerIds: [0], pollsByWorker: { 0: [poll(10, 20, 3)] } });
    const trace = fakeTrace({ taskSpawnTimes: { 3: 5 }, taskInstrumented: { 3: true } });
    const data = computeTaskDetailData(src, trace, 3);
    expect(data.hasTerminate).toBe(false);
    expect(data.lifetimeNs).toBeNull();
    expect(data.terminateTs).toBeNull();
  });

  it("defaults taskInstrumented to true and carries the task dumps", () => {
    const dumps: TaskDump[] = [{ timestamp: 15, callchain: ["a", "b"] }];
    const src = source({ workerIds: [0], pollsByWorker: { 0: [poll(10, 20, 8)] } });
    const trace = fakeTrace({ taskDumps: { 8: dumps } });
    const data = computeTaskDetailData(src, trace, 8);
    // No taskInstrumented entry => instrumented (the `?? true` default).
    expect(data.isInstrumented).toBe(true);
    expect(data.taskDumps).toEqual(dumps);
  });
});

// ── formatTaskDetailSummary - the label assembly ──────────────────────────

describe("formatTaskDetailSummary (label parts)", () => {
  const basePolls = [poll(100, 200, 42), poll(300, 400, 42)];
  const base = source({ workerIds: [0], pollsByWorker: { 0: basePolls } });

  it("assembles id, location, poll/wake counts, lifetime, and completion mark", () => {
    const trace = fakeTrace({
      spawnLocations: { loc: "src/foo/bar.rs:12" },
      // A real parse fills taskSpawnLocs from every poll's spawn_loc, so a
      // fixture that sets only the poll's spawnLocId is not a shape the
      // parser can emit.
      taskSpawnLocs: { 42: "loc" },
      taskSpawnTimes: { 42: 40 },
      taskTerminateTimes: { 42: 700 },
      taskInstrumented: { 42: true },
    });
    const data = computeTaskDetailData(
      source({ workerIds: [0], pollsByWorker: { 0: basePolls }, wakesByTask: { 42: [wake(50, 5)] } }),
      trace,
      42,
    );
    const expected =
      `Task 0x2a — src/foo/bar.rs:12 · 2 polls · 1 wakes · lifetime ${formatHumanDuration(660)} ✓`;
    expect(formatTaskDetailSummary(data)).toBe(expected);
  });

  it("drops the wake count for an uninstrumented task", () => {
    const trace = fakeTrace({ taskInstrumented: { 42: false } });
    const data = computeTaskDetailData(base, trace, 42);
    expect(formatTaskDetailSummary(data)).toBe("Task 0x2a · 2 polls");
  });
});

// ── spawnLocLabel ─────────────────────────────────────────────────────────

describe("spawnLocLabel (the gutter form)", () => {
  it("drops directories and the trailing column", () => {
    expect(
      spawnLocLabel(
        "-cargobrazil/amzn_s3_cds_client-0.1.609/src/discovery/full_ok_view_discovery.rs:237:28",
      ),
    ).toBe("full_ok_view_discovery.rs:237");
  });

  it("keeps a location that carries no column", () => {
    expect(spawnLocLabel("src/foo/bar.rs:12")).toBe("bar.rs:12");
  });

  it("passes through a location with no line info at all", () => {
    expect(spawnLocLabel("src/foo/bar.rs")).toBe("bar.rs");
    expect(spawnLocLabel("tokio::spawn")).toBe("tokio::spawn");
  });

  it("is null for a task with no recorded location", () => {
    expect(spawnLocLabel(null)).toBeNull();
  });
});

describe("spawnLocLink (what the label does when clicked)", () => {
  const REGISTRY =
    "/home/rcoh/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/hyper-util-0.1.20/src/rt/tokio.rs:115:9";

  it("links a dependency path to its exact source line on docs.rs", () => {
    const link = spawnLocLink(REGISTRY);
    expect(link).not.toBeNull();
    expect(link!.label).toBe("tokio.rs:115");
    expect(link!.full).toBe(REGISTRY);
    // The line is the anchor and the column is dropped: a spawn location ends
    // in `:line:col`, unlike the `:line` a stack frame carries.
    expect(link!.href).toBe(
      "https://docs.rs/hyper-util/0.1.20/src/hyper_util/rt/tokio.rs.html#115",
    );
  });

  it("offers no link for first-party code, which names no published crate", () => {
    const link = spawnLocLink("examples/metrics-service/src/main.rs:334:14");
    expect(link).not.toBeNull();
    expect(link!.label).toBe("main.rs:334");
    expect(link!.href).toBeNull();
    // The full path still travels, so the fallback has something to copy.
    expect(link!.full).toBe("examples/metrics-service/src/main.rs:334:14");
  });

  it("is null for a task with no recorded location", () => {
    expect(spawnLocLink(null)).toBeNull();
  });
});

// ── wakerLabelFor ─────────────────────────────────────────────────────────

describe("wakerLabelFor", () => {
  const trace = fakeTrace({
    spawnLocations: { L: "crate/mod/handler.rs:9" },
    taskSpawnLocs: { 7: "L" },
  });

  it("labels runtime/worker wakes 'io'", () => {
    expect(wakerLabelFor(0, trace, 2)).toBe("io"); // 0 => io
    expect(wakerLabelFor(1, trace, 2)).toBe("io"); // within worker-id range
    expect(wakerLabelFor(2, trace, 2)).toBe("io"); // upper bound inclusive
  });

  it("labels a tracked waker with its spawn filename", () => {
    expect(wakerLabelFor(7, trace, 2)).toBe("handler.rs:9");
  });

  it("falls back to the hex id when the waker has no spawn location", () => {
    expect(wakerLabelFor(100, trace, 2)).toBe("task 0x64");
  });
});

// ── buildTaskDetailRenderModel - geometry ─────────────────────────────────

/** A hand-built TaskDetailData (bypasses computePollWakes for geometry). */
function detailData(o: {
  polls: PollSpan[];
  pollWakes?: (PollWakeInfo | null)[];
  spawnTs?: number | null;
  terminateTs?: number | null;
  taskDumps?: TaskDump[];
  completeWindow?: { start: number; end: number; cutPollEnds?: number[] } | null;
}): TaskDetailData {
  const hasTerminate = o.terminateTs != null;
  return {
    ...EMPTY_TASK_DETAIL_DATA,
    completeWindow: o.completeWindow ?? null,
    taskId: 1,
    polls: o.polls,
    pollWakes: o.pollWakes ?? o.polls.map(() => null),
    pollCount: o.polls.length,
    spawnTs: o.spawnTs ?? null,
    terminateTs: o.terminateTs ?? null,
    hasTerminate,
    taskDumps: o.taskDumps ?? [],
    hasPolls: o.polls.length > 0,
  };
}

function wakeInfo(effectiveWake: number, wakerTaskId: number, label: string): PollWakeInfo {
  return { wake: wake(effectiveWake, wakerTaskId), effectiveWake, wakerLabel: label };
}

describe("buildTaskDetailRenderModel: wake bands", () => {
  it("renders spawn-to-first-poll as a scheduling delay without a waker", () => {
    const spawnTs = 1_000_000;
    const firstPollTs = 8_135_941;
    const data = detailData({
      polls: [poll(firstPollTs, firstPollTs + 100_000, 1)],
      spawnTs,
    });
    const m = buildTaskDetailRenderModel({
      data,
      viewStart: 0,
      viewEnd: 10_000_000,
      drawW: 1000,
    });

    expect(m.schedulingBands).toEqual([
      {
        kind: "spawn",
        x1: 100,
        x2: 813.5941,
        delayNs: 7_135_941,
        severity: "high",
        showDelayLabel: true,
      },
    ]);
    expect(m.wakeRegions).toHaveLength(0);

    const hit = m.hitRegions.find((r) => r.type === "scheduled");
    expect(hit?.detail).toBe(
      "Scheduled — waiting 7.14ms for first poll after task spawn",
    );
    expect(
      statusTextAt(m, 500, BAND_TOP + BAND_H / 2),
    ).toBe("⏳ Scheduled — waiting 7.14ms for first poll after task spawn");
  });

  it("uses spawn for the first poll and TaskMeta for later polls", () => {
    const first = {
      ...poll(4_000_000, 4_100_000, 1),
      schedulingDelay: 2_000_000,
    };
    const second = {
      ...poll(8_000_000, 8_100_000, 1),
      schedulingDelay: 2_000_000,
    };
    const data = detailData({
      polls: [first, second],
      pollWakes: [
        wakeInfo(3_000_000, 10, "first.rs:1"),
        wakeInfo(7_000_000, 20, "second.rs:1"),
      ],
      spawnTs: 1_000_000,
    });
    const model = buildTaskDetailRenderModel({
      data,
      viewStart: 0,
      viewEnd: 10_000_000,
      drawW: 1000,
    });

    expect(model.schedulingBands).toEqual([
      {
        kind: "spawn",
        x1: 100,
        x2: 400,
        delayNs: 3_000_000,
        severity: "high",
        showDelayLabel: true,
      },
      {
        kind: "task-meta",
        x1: 600,
        x2: 800,
        delayNs: 2_000_000,
        severity: "high",
        showDelayLabel: true,
      },
    ]);
    expect(model.wakeRegions).toHaveLength(0);
    expect(
      model.hitRegions
        .filter((region) => region.type === "scheduled")
        .map((region) => region.detail),
    ).toEqual([
      "Scheduled — waiting 3ms for first poll after task spawn",
      "Scheduled — waiting 2ms for worker to poll (measured by Tokio)",
    ]);
  });

  it("colours bands by delay severity and gates the labels on width", () => {
    // 1:1 ns->x would need a huge drawW; use a 10ms window / 1000px so the
    // three severities and both width thresholds are all exercised.
    const data = detailData({
      polls: [poll(3_000_000, 3_100_000, 1), poll(5_000_000, 5_100_000, 1), poll(8_000_000, 8_100_000, 1)],
      pollWakes: [
        wakeInfo(1_000_000, 20, "a.rs:1"), // delay 2ms  -> high, w=200
        wakeInfo(4_950_000, 21, "b.rs:2"), // delay 50us -> low,  w=5
        wakeInfo(7_500_000, 22, "c.rs:3"), // delay 500us-> mid,  w=50
      ],
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 10_000_000, drawW: 1000 });
    expect(m.schedulingBands.map((b) => b.severity)).toEqual(["high", "low", "mid"]);
    // Width thresholds: delay label when > 25px, waker label when > 40px.
    expect(m.schedulingBands.map((b) => b.showDelayLabel)).toEqual([true, false, true]);
    expect(
      m.schedulingBands.map((b) => b.kind === "wake" && b.showWakerLabel),
    ).toEqual([true, false, true]);
    // A waker region exists only for the labelled (w>40) bands.
    expect(m.wakeRegions.map((r) => r.wakerTaskId)).toEqual([20, 22]);
    // Hit regions for the bands are typed "scheduled" and come first.
    expect(m.hitRegions.filter((r) => r.type === "scheduled")).toHaveLength(3);
  });
});

describe("buildTaskDetailRenderModel: poll sections", () => {
  it("renders per-poll bars when polls fit the pixel budget", () => {
    const data = detailData({ polls: [poll(100, 150, 1), poll(300, 350, 1), poll(600, 650, 1)] });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.coverage).toBeNull();
    expect(m.pollBars.map((b) => [b.x1, b.x2])).toEqual([
      [100, 150],
      [300, 350],
      [600, 650],
    ]);
    expect(m.visiblePolls).toBe(3);
    expect(m.hitRegions.filter((r) => r.type === "polling")).toHaveLength(3);
  });

  it("switches to a coverage histogram when polls outnumber pixels", () => {
    // 20 polls into a 10px draw area (visiblePolls > drawW).
    const polls = Array.from({ length: 20 }, (_, i) => poll(i * 50, i * 50 + 10, 1));
    const data = detailData({ polls });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 10 });
    expect(m.pollBars).toHaveLength(0);
    expect(m.coverage).not.toBeNull();
    expect(m.coverage!.length).toBe(10);
    expect(m.visiblePolls).toBe(20);
    // One coarse polling hit region spans the whole band at this density.
    const polling = m.hitRegions.filter((r) => r.type === "polling");
    expect(polling).toHaveLength(1);
    expect(polling[0]!.detail).toContain("20 polls in view");
  });
});

describe("task detail on a trace sealed incomplete", () => {
  // Every worker's events are present only within [100, 500].
  const completeWindow = { start: 100, end: 500 };

  it("does not pair a poll with a wake an earlier poll consumed, nor past the window", () => {
    const src = source({
      workerIds: [0, 1],
      pollsByWorker: { 0: [poll(205, 210, 42), poll(400, 410, 42), poll(1000, 1010, 42)] },
      wakesByTask: { 42: [wake(200, 5), wake(700, 5)] },
    });
    const trace = { ...fakeTrace({}), completeWindow } as ParsedTrace;
    const data = computeTaskDetailData(src, trace, 42);
    expect(data.pollWakes.map((pw) => pw?.effectiveWake ?? null)).toEqual([200, null, null]);
    expect(data.completeWindow).toEqual(completeWindow);
  });

  it("hatches a gap reaching past the window instead of drawing it idle", () => {
    const data = detailData({
      polls: [poll(200, 250, 1), poll(300, 350, 1), poll(900, 950, 1)],
      completeWindow,
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands.map((b) => [b.x1, b.x2, b.incomplete])).toEqual([
      [250, 300, false],
      [350, 900, true],
    ]);
    const idle = m.hitRegions.filter((r) => r.type === "idle").map((r) => r.detail);
    // The next poll proves a wake happened; it is just not on record (for
    // example, an earlier poll consumed the latest one).
    expect(idle[0]).toMatch(/^Idle — .* until the next poll; no wake of its own was recorded$/);
    expect(idle[1]).toMatch(/^Unknown — .* the trace is incomplete; a wake or poll of this task may be missing/);
  });

  it("keeps the stack-trace hint on a hatched gap that has task dumps", () => {
    const data = detailData({
      polls: [poll(200, 250, 1), poll(900, 950, 1)],
      completeWindow,
    });
    const withDump = { ...data, taskDumps: [{ timestamp: 220 } as never] };
    const m = buildTaskDetailRenderModel({ data: withDump, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands.map((b) => [b.incomplete, b.hasDump])).toEqual([[true, true]]);
    expect(m.hitRegions.find((r) => r.type === "idle")!.detail).toMatch(/\(click for async stack trace\)$/);
  });

  it("does not hatch a gap that only crosses a cut poll's end", () => {
    // A complete load whose worker was mid-poll at its start: no edge is ragged.
    const data = detailData({
      polls: [poll(200, 250, 1), poll(900, 950, 1)],
      completeWindow: { start: -Number.MAX_VALUE, end: Number.MAX_VALUE, cutPollEnds: [600] },
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands.map((b) => [b.x1, b.x2, b.incomplete])).toEqual([[250, 900, false]]);
  });

  it("does not hatch a gap whose next poll has a measured delay", () => {
    const data = detailData({
      polls: [poll(200, 250, 1), { ...poll(900, 950, 1), schedulingDelay: 100 }],
      completeWindow,
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands.map((b) => [b.x1, b.x2, b.incomplete])).toEqual([[250, 800, false]]);
  });

  it("does not hatch a gap whose next poll kept its inferred wake", () => {
    // The gap starts before the window, but the wake at 350 is inside it, so
    // its pairing (and the delay band) stands.
    const data = detailData({
      polls: [poll(200, 250, 1), poll(400, 450, 1)],
      pollWakes: [null, wakeInfo(350, 5, "io")],
      completeWindow: { start: 300, end: 500 },
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands.map((b) => [b.x1, b.x2, b.incomplete])).toEqual([[250, 350, false]]);
  });

  it("draws no spawn delay when the spawn precedes the window", () => {
    const data = detailData({ polls: [poll(300, 350, 1)], spawnTs: 50, completeWindow });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.schedulingBands.filter((b) => b.kind === "spawn")).toHaveLength(0);
  });
});

describe("buildTaskDetailRenderModel: idle gaps + lifespan", () => {
  it("draws an idle band between polls when no wake covers the gap", () => {
    const data = detailData({ polls: [poll(100, 150, 1), poll(300, 350, 1)] });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands).toHaveLength(1);
    expect([m.idleBands[0]!.x1, m.idleBands[0]!.x2]).toEqual([150, 300]);
    expect(m.idleBands[0]!.hasDump).toBe(false);
    expect(m.hitRegions.some((r) => r.type === "idle")).toBe(true);
  });

  it("suppresses the idle band when the next poll's wake covers the gap", () => {
    const data = detailData({
      polls: [poll(100, 150, 1), poll(300, 350, 1)],
      // The second poll's wake starts at/behind the gap start -> wake owns it.
      pollWakes: [null, wakeInfo(140, 5, "io")],
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands).toHaveLength(0);
  });

  it("suppresses the idle band when direct readiness covers the gap", () => {
    const next = {
      ...poll(300, 350, 1),
      schedulingDelay: 160,
    };
    const data = detailData({ polls: [poll(100, 150, 1), next] });
    const m = buildTaskDetailRenderModel({
      data,
      viewStart: 0,
      viewEnd: 1000,
      drawW: 1000,
    });
    expect(m.idleBands).toHaveLength(0);
  });

  it("attaches each poll's capture to its following idle gap", () => {
    const data = detailData({
      polls: [poll(100, 150, 1), poll(300, 350, 1), poll(600, 650, 1)],
      taskDumps: [
        { timestamp: 101, callchain: ["first"] },
        { timestamp: 301, callchain: ["second"] },
      ],
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands.map((b) => b.dumps.map((d) => d.timestamp))).toEqual([[101], [301]]);
    expect(
      m.hitRegions.filter((r) => r.dumps !== null && r.dumps.length > 0),
    ).toHaveLength(2);
  });

  it("carries a capture across a legacy synthetic poll with no fresh capture", () => {
    const data = detailData({
      polls: [poll(100, 150, 1), poll(300, 350, 1), poll(600, 650, 1)],
      pollWakes: [null, wakeInfo(140, 5, "self"), null],
      taskDumps: [{ timestamp: 101, callchain: ["legacy"] }],
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands).toHaveLength(1);
    expect(m.idleBands[0]!.dumps.map((d) => d.timestamp)).toEqual([101]);
  });

  it("prefers a fresh capture after a wake-owned gap", () => {
    const data = detailData({
      polls: [poll(100, 150, 1), poll(300, 350, 1), poll(600, 650, 1)],
      pollWakes: [null, wakeInfo(140, 5, "self"), null],
      taskDumps: [
        { timestamp: 101, callchain: ["stale"] },
        { timestamp: 301, callchain: ["fresh"] },
      ],
    });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.idleBands).toHaveLength(1);
    expect(m.idleBands[0]!.dumps.map((d) => d.timestamp)).toEqual([301]);
  });

  it("places the lifespan bar with spawn/done edges inside the view", () => {
    const data = detailData({ polls: [poll(100, 200, 1)], spawnTs: 50, terminateTs: 800 });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.lifespan).toEqual({ x1: 50, x2: 800, showSpawn: true, showDone: true });
  });

  it("shows the spawn edge when termination was not observed", () => {
    const data = detailData({ polls: [poll(100, 200, 1)], spawnTs: 50 });
    const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });
    expect(m.lifespan).toEqual({ x1: 50, x2: 1000, showSpawn: true, showDone: false });
  });
});

// ── Hit-region ordering + status/waker lookups ────────────────────────────

describe("hit-region order + status/waker lookups", () => {
  const data = detailData({
    polls: [poll(100, 150, 1), poll(400, 450, 1)],
    pollWakes: [wakeInfo(0, 9, "a.rs:1"), null], // wide wake band on poll 0
    taskDumps: [],
  });
  const m = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 1000 });

  it("emits hit regions in scheduled -> polling -> idle order", () => {
    const types = m.hitRegions.map((r) => r.type);
    const firstPolling = types.indexOf("polling");
    const firstIdle = types.indexOf("idle");
    expect(types.indexOf("scheduled")).toBe(0);
    expect(firstPolling).toBeGreaterThan(0);
    expect(firstIdle).toBeGreaterThan(firstPolling);
  });

  it("statusTextAt reads the first region under the pointer with its icon", () => {
    // A poll bar at x in [100,150], within the band vertically.
    const midBand = BAND_TOP + BAND_H / 2;
    expect(statusTextAt(m, 120, midBand)).toContain("⚡");
    expect(statusTextAt(m, 120, midBand)).toContain("Polling");
    // Above the band -> no region.
    expect(statusTextAt(m, 120, BAND_TOP - 5)).toBe("");
    // The scheduled band (x in [0,100]).
    expect(statusTextAt(m, 50, midBand)).toContain("⏳");
  });

  it("wakeRegionAt hits only within the waker-label strip below the band", () => {
    const inStrip = BAND_TOP + BAND_H + 10;
    expect(wakeRegionAt(m, 50, inStrip)?.wakerTaskId).toBe(9);
    // Inside the band (not the label strip) -> no waker region.
    expect(wakeRegionAt(m, 50, BAND_TOP + 5)).toBeNull();
  });

  it("returns nothing for a degenerate view (drawW <= 0 / no polls)", () => {
    const empty = buildTaskDetailRenderModel({ data, viewStart: 0, viewEnd: 1000, drawW: 0 });
    expect(empty.schedulingBands).toHaveLength(0);
    expect(empty.pollBars).toHaveLength(0);
    expect(empty.hitRegions).toHaveLength(0);
    expect(hitRegionAt(empty, 10, BAND_TOP + 1)).toBeNull();
  });
});

// ── firstVisibleByEnd (windowing) ─────────────────────────────────────────

describe("firstVisibleByEnd", () => {
  it("finds the first poll whose end reaches viewStart", () => {
    const polls = [poll(0, 100, 1), poll(200, 300, 1), poll(400, 500, 1)];
    expect(firstVisibleByEnd(polls, 0)).toBe(0);
    // viewStart between poll 0's end and poll 1's start -> poll 1 is first.
    expect(firstVisibleByEnd(polls, 150)).toBe(1);
    expect(firstVisibleByEnd(polls, 450)).toBe(2);
    expect(firstVisibleByEnd(polls, 9999)).toBe(3);
  });
});
