// Lane render/click/hover tests over a recording 2D-context stub and
// synthetic lane data: no DOM, no trace parse.

import { QueueSampleIndex } from "../../../lib/trace/queue-samples.js";
import { EMPTY_WAKE_INDEX } from "../../../lib/trace/wake-index.js";
import { ColumnarWorkerSpans } from "../../../lib/trace/columnar-worker-spans.js";
import { describe, it, expect } from "vitest";
import {
  LANE_ROW_H,
  RUNTIME_HEADER_H,
  renderLanes,
  sharedVisibleMaxQueue,
  type LaneDrawContext,
  type LanesRenderInput,
} from "./render.js";
import { laneRowLayout } from "../../../lib/canvas/layout.js";
import {
  EMPTY_RUNTIME_METRICS,
  type RuntimeMetrics,
} from "../../../lib/trace/runtime-metrics-model.js";
import { resolveLaneClick } from "./click.js";
import { assembleLaneHover } from "./hover.js";
import type { PollSpan, TracingSpan, WorkerLane } from "../../../types/trace.js";
import type { TimePanelLayout } from "../../../types/state.js";

/** One worker's local-queue slice from plain records. */
const localSlice = (recs: { t: number; local: number }[]) =>
  QueueSampleIndex.fromRecordMap({ 0: recs }).forWorker(0);


// ── Recording context ────────────────────────────────────────────────────

interface FillRectCall {
  x: number;
  y: number;
  w: number;
  h: number;
  fill: string;
}

interface Recording {
  ctx: LaneDrawContext;
  fillRects: number;
  /** Each fillRect with the fillStyle in force, for colour-ordering checks. */
  fillRectCalls: FillRectCall[];
  strokes: number;
  setLineDashes: number;
  fills: number;
  fillTexts: string[];
}

function recordingCtx(): Recording {
  const rec: Recording = {
    fillRects: 0,
    fillRectCalls: [],
    strokes: 0,
    setLineDashes: 0,
    fills: 0,
    fillTexts: [],
    ctx: null as unknown as LaneDrawContext,
  };
  rec.ctx = {
    fillStyle: "#000",
    strokeStyle: "#000",
    lineWidth: 1,
    lineJoin: "miter",
    font: "",
    textAlign: "left",
    clearRect: () => {},
    fillRect: (x: number, y: number, w: number, h: number) => {
      rec.fillRects++;
      rec.fillRectCalls.push({ x, y, w, h, fill: String(rec.ctx.fillStyle) });
    },
    fillText: (t: string) => {
      rec.fillTexts.push(t);
    },
    beginPath: () => {},
    moveTo: () => {},
    lineTo: () => {},
    stroke: () => {
      rec.strokes++;
    },
    fill: () => {
      rec.fills++;
    },
    closePath: () => {},
    setLineDash: () => {
      rec.setLineDashes++;
    },
  };
  return rec;
}

// ── Synthetic layout + lane data ─────────────────────────────────────────

function layout(viewStart: number, viewEnd: number, drawW: number): TimePanelLayout {
  const labelW = 100;
  const span = viewEnd - viewStart || 1;
  return {
    pw: labelW + drawW,
    labelW,
    drawW,
    nsToPanelX: (ns) => labelW + ((ns - viewStart) / span) * drawW,
    nsToPanelXClamped: (ns) =>
      labelW + Math.max(0, Math.min(drawW, ((ns - viewStart) / span) * drawW)),
    panelXToNs: (x) => viewStart + ((x - labelW) / drawW) * span,
  };
}

function emptyLane(): WorkerLane {
  return { polls: [], parks: [], actives: [], cpuSampleTimes: [] };
}

function baseInput(over: Partial<LanesRenderInput>): LanesRenderInput {
  return {
    workerIds: [0],
    workerSpans: { 0: emptyLane() },
    runtimeMetrics: EMPTY_RUNTIME_METRICS,
    runtimeTaskSpawns: new Map(),
    laneIdentity: new Map(),
    runtimeAccents: new Map(),
    queueSampleIndex: QueueSampleIndex.fromRecordMap({}),
    wakeIndex: EMPTY_WAKE_INDEX,
    spansById: new Map(),
    blockInPlaceGaps: [],
    hasCpuTime: false,
    hasSchedWait: false,
    hasLocalQueueDepth: true,
    viewStart: 0,
    viewEnd: 1000,
    selectedTaskId: null,
    selectedSpanIds: new Set(),
    hoveredWakerTaskId: null,
    spawnScopeTaskIds: new Set<number>(),
    pinnedPoll: null,
    sharedMaxQ: 1,
    dimmer: (c) => c,
    ...over,
  };
}

function poll(start: number, end: number, taskId = 1): PollSpan {
  return { start, end, taskId, spawnLocId: null, spawnLoc: null };
}

// ── Downsample / coalesce usage ───────────────────────────

describe("renderLanes: pixel-bounded fills (downsample+coalesce)", () => {
  it.each(["object", "columnar"] as const)(
    "renders a long selected poll after a short selected poll in the same pixel (%s)",
    (representation) => {
      const lane = {
        ...emptyLane(),
        polls: [poll(10, 11, 7), poll(12, 500, 7)],
      };
      const workerSpans = representation === "columnar"
        ? ColumnarWorkerSpans.fromWorkerSpans({ 0: lane }).workerLanes()
        : { 0: lane };
      const rec = recordingCtx();
      renderLanes(
        rec.ctx,
        baseInput({ workerSpans, selectedTaskId: 7 }),
        { time: layout(0, 1000, 100), height: 60 },
      );
      // Both starts map to pixel 1; the long poll must still cover its midpoint.
      const midpoint = ((12 + 500) / 2) / 1000 * 100;
      expect(rec.fillRectCalls.some((call) =>
        call.fill === "#ffeb3b" && call.y === 10 && call.h === 20 &&
        call.x <= midpoint && call.x + call.w >= midpoint,
      )).toBe(true);
    },
  );

  it.each(["object", "columnar"] as const)(
    "tints an active period only when its CPU ratio is known (%s)",
    (representation) => {
      const lane = {
        ...emptyLane(),
        actives: [
          { start: 0, end: 400, ratio: null },
          { start: 500, end: 900, ratio: 1 },
        ],
      };
      const workerSpans = representation === "columnar"
        ? ColumnarWorkerSpans.fromWorkerSpans({ 0: lane }).workerLanes()
        : { 0: lane };
      const rec = recordingCtx();
      renderLanes(
        rec.ctx,
        baseInput({ workerSpans, hasCpuTime: true }),
        { time: layout(0, 1000, 100), height: 60 },
      );
      const tints = rec.fillRectCalls.filter((c) =>
        ["#1a2a1a", "#2a2a1a", "#2a1a1a"].includes(c.fill),
      );
      expect(tints.map((c) => [c.fill, c.w])).toEqual([["#1a2a1a", 40]]);
    },
  );

  it("draws O(width) fillRects for a million polls, not O(polls)", () => {
    const drawW = 200;
    const n = 1_000_000;
    const polls: PollSpan[] = [];
    // Contiguous 1ns polls over [0, n): far more polls than pixel columns.
    for (let i = 0; i < n; i++) polls.push(poll(i, i + 1, (i % 7) + 1));
    const rec = recordingCtx();
    renderLanes(
      rec.ctx,
      baseInput({
        workerSpans: { 0: { ...emptyLane(), polls } },
        viewStart: 0,
        viewEnd: n,
      }),
      { time: layout(0, n, drawW), height: 60 },
    );
    // Poll band is downsampled to <= drawW representatives then coalesced, so
    // the total fillRects stay within a small multiple of the column count -
    // never anywhere near the poll count.
    expect(rec.fillRects).toBeLessThanOrEqual(drawW + 5);
    expect(rec.fillRects).toBeLessThan(n);
  });

  it("batches the local-queue step line to one stroke per lane, not per sample", () => {
    const drawW = 300;
    const n = 500_000;
    const samples: { t: number; local: number }[] = [];
    for (let i = 0; i < n; i++) samples.push({ t: i, local: (i % 11) + 1 });
    const rec = recordingCtx();
    renderLanes(
      rec.ctx,
      baseInput({
        queueSampleIndex: QueueSampleIndex.fromRecordMap({ 0: samples }),
        viewStart: 0,
        viewEnd: n,
        sharedMaxQ: 11,
      }),
      { time: layout(0, n, drawW), height: 60 },
    );
    // Whole-canvas strokes: queue(1 style) + separator(1 style) = 2 stroke()
    // calls for one lane, independent of the 500k samples.
    expect(rec.strokes).toBeLessThanOrEqual(2);
    // The batcher hoists dash state; the solid queue/separator styles never
    // touch setLineDash on the draw path.
    expect(rec.setLineDashes).toBe(0);
    expect(rec.fillTexts.some((t) => t.startsWith("q:"))).toBe(true);
  });

  it("batches open-ended dashed markers: one dash-style stroke for many markers", () => {
    const drawW = 400;
    const polls: PollSpan[] = [];
    for (let i = 0; i < 10_000; i++) {
      const p = poll(i * 10, i * 10 + 5, 1);
      p.openEnded = true;
      polls.push(p);
    }
    const rec = recordingCtx();
    renderLanes(
      rec.ctx,
      baseInput({
        workerSpans: { 0: { ...emptyLane(), polls } },
        viewStart: 0,
        viewEnd: 100_000,
      }),
      { time: layout(0, 100_000, drawW), height: 60 },
    );
    // All open-ended markers of a lane drain in ONE dashed stroke; setLineDash
    // fires at most once for that style (then reset once) - not 10k times.
    expect(rec.setLineDashes).toBeLessThanOrEqual(2);
    expect(rec.strokes).toBeLessThanOrEqual(3); // openpoll + separator (+reset)
  });
});

describe("renderLanes: fixed-height rows + inner-scroll windowing", () => {
  // Each worker gets queue samples so its lane emits a "q:" label when drawn -
  // a cheap per-drawn-row marker to count.
  function workersInput(ids: number[]): LanesRenderInput {
    const workerSpans: Record<number, WorkerLane> = {};
    const samples: Record<number, { t: number; local: number }[]> = {};
    for (const id of ids) {
      workerSpans[id] = emptyLane();
      samples[id] = [
        { t: 0, local: 1 },
        { t: 1000, local: 2 },
      ];
    }
    return baseInput({
      workerIds: ids,
      workerSpans,
      queueSampleIndex: QueueSampleIndex.fromRecordMap(samples),
      viewStart: 0,
      viewEnd: 1000,
      sharedMaxQ: 2,
    });
  }
  const flatRows = (ids: number[]) =>
    laneRowLayout([{ name: "", inferred: true, workerIds: ids }], LANE_ROW_H, RUNTIME_HEADER_H);
  const qLabelCount = (texts: string[]) => texts.filter((t) => t.startsWith("q:")).length;

  it("draws every worker at LANE_ROW_H when the box fits them all", () => {
    const ids = [10, 11, 12, 13];
    const rec = recordingCtx();
    renderLanes(rec.ctx, workersInput(ids), {
      time: layout(0, 1000, 300),
      height: ids.length * LANE_ROW_H, // 240 - fits all 4
      rowLayout: flatRows(ids),
      scrollTop: 0,
    });
    expect(qLabelCount(rec.fillTexts)).toBe(4);
  });

  it("only draws the rows inside the scroll window (virtualized)", () => {
    const ids = [10, 11, 12, 13];
    const rec = recordingCtx();
    // A 120px box shows exactly 2 fixed 60px rows.
    renderLanes(rec.ctx, workersInput(ids), {
      time: layout(0, 1000, 300),
      height: 120,
      rowLayout: flatRows(ids),
      scrollTop: 0,
    });
    expect(qLabelCount(rec.fillTexts)).toBe(2);
  });

  it("shifts the drawn window by scrollTop", () => {
    const ids = [10, 11, 12, 13];
    // Scrolled past the first two rows: rows 2 + 3 are the visible window.
    const rec = recordingCtx();
    renderLanes(rec.ctx, workersInput(ids), {
      time: layout(0, 1000, 300),
      height: 120,
      rowLayout: flatRows(ids),
      scrollTop: 120,
    });
    expect(qLabelCount(rec.fillTexts)).toBe(2);
  });

  // A stable-tokio trace carries local_queue 0 on every event. Zeros still
  // plot (a flat line at the baseline plus a q: label), so the capability
  // flag is what has to suppress the series, not the values.
  it("drops the queue step line when the trace has no local-queue depth", () => {
    const ids = [10, 11];
    const sentinels = Object.fromEntries(
      ids.map((id) => [
        id,
        [
          { t: 0, local: 0 },
          { t: 1000, local: 0 },
        ],
      ]),
    );
    const render = (hasLocalQueueDepth: boolean): Recording => {
      const rec = recordingCtx();
      renderLanes(
        rec.ctx,
        { ...workersInput(ids), queueSampleIndex: QueueSampleIndex.fromRecordMap(sentinels), hasLocalQueueDepth },
        {
          time: layout(0, 1000, 300),
          height: ids.length * LANE_ROW_H,
          rowLayout: flatRows(ids),
          scrollTop: 0,
        },
      );
      return rec;
    };
    expect(qLabelCount(render(true).fillTexts)).toBe(2);
    expect(qLabelCount(render(false).fillTexts)).toBe(0);
  });

  it("draws a runtime header band with name + worker count per group", () => {
    const rows = laneRowLayout(
      [
        { name: "a", inferred: false, workerIds: [0, 1] },
        { name: "b", inferred: false, workerIds: [2] },
      ],
      LANE_ROW_H,
      RUNTIME_HEADER_H,
    );
    const rec = recordingCtx();
    renderLanes(rec.ctx, workersInput([0, 1, 2]), {
      time: layout(0, 1000, 300),
      height: 300, // fits both headers + all workers
      rowLayout: rows,
      scrollTop: 0,
    });
    expect(rec.fillTexts).toContain("runtime: a");
    expect(rec.fillTexts).toContain("runtime: b");
    expect(rec.fillTexts).toContain("2 workers");
    expect(rec.fillTexts).toContain("1 worker");
  });

  it("draws a runtime-metrics lane with its runtime name + current/peak values", () => {
    const rows = metricsRows(false);
    const rec = recordingCtx();
    renderLanes(rec.ctx, {
      ...workersInput([0]),
      runtimeMetrics: metricsFixture(),
      runtimeTaskSpawns: new Map([["main", [100, 101, 500]]]),
    }, {
      time: layout(0, 1000, 300),
      height: 300,
      rowLayout: rows,
      scrollTop: 0,
    });
    expect(rec.fillTexts).toContain("main runtime metrics");
    // The point reading is the level at the view's right edge - the LAST sample
    // (q 7 / 194 tasks) - and the trace peak rides alongside it.
    expect(rec.fillTexts).toContain("global queue: 7 at view end \u00b7 peak 7");
    expect(rec.fillTexts).toContain("alive tasks: 194 at view end \u00b7 peak 194");
    expect(rec.fillTexts).toContain("spawn peak:3 tasks/s");
  });

  it("a folded runtime-metrics lane keeps its numbers and drops the chart", () => {
    const rec = recordingCtx();
    renderLanes(rec.ctx, { ...workersInput([0]), runtimeMetrics: metricsFixture() }, {
      time: layout(0, 1000, 300),
      height: 300,
      rowLayout: metricsRows(true),
      scrollTop: 0,
    });
    // The headline numbers survive the fold - that is the point of the strip.
    expect(rec.fillTexts).toContain("global queue: 7 at view end \u00b7 peak 7");
    expect(rec.fillTexts).toContain("alive tasks: 194 at view end \u00b7 peak 194");
    // The title is NOT repeated: one line has no room for both, and the label
    // gutter names the row (labels.test.ts pins that).
    expect(rec.fillTexts).not.toContain("main runtime metrics");
  });

  it("labels alive tasks unavailable when an old runtime schema omitted them", () => {
    const metrics = metricsFixture();
    const main = metrics.byRuntime.get("")!;
    main.aliveTasksAvailable = false;
    main.samples = main.samples.map((sample) => ({ ...sample, aliveTasks: null }));
    const rec = recordingCtx();
    renderLanes(rec.ctx, { ...workersInput([0]), runtimeMetrics: metrics }, {
      time: layout(0, 1000, 300),
      height: 300,
      rowLayout: metricsRows(false),
      scrollTop: 0,
    });
    expect(rec.fillTexts).toContain("alive tasks: unavailable");
    expect(rec.fillTexts.some((text) => text.startsWith("alive tasks: 0"))).toBe(false);
  });
});

/** Layout with a summary lane for the inferred "main" group, folded or not. */
function metricsRows(collapsed: boolean) {
  return laneRowLayout(
    [{ name: "main", inferred: true, workerIds: [0] }],
    LANE_ROW_H,
    RUNTIME_HEADER_H,
    {},
    { runtimes: new Set(["main"]), collapsed: { main: collapsed } },
  );
}

/** Two samples for the unnamed default runtime (the "main" group's wire key). */
function metricsFixture(): RuntimeMetrics {
  const mk = (t: number, q: number, tasks: number) => ({
    t,
    runtimeName: "",
    globalQueue: q,
    aliveTasks: tasks,
  });
  return {
    present: true,
    summedGlobalQueue: [],
    byRuntime: new Map([
      [
        "",
        {
          samples: [mk(100, 5, 190), mk(500, 7, 194)],
          aliveTasksAvailable: true,
          maxAliveTasks: 194,
          maxGlobalQueue: 7,
        },
      ],
    ]),
  };
}

describe("sharedVisibleMaxQueue", () => {
  it("is the max local depth over the visible window, min 1", () => {
    const s = {
      0: [
        { t: 0, local: 3 },
        { t: 100, local: 9 },
        { t: 200, local: 2 },
      ],
      1: [{ t: 150, local: 5 }],
    };
    // Window [90, 160] sees worker0's 9 (via <=/>= backup) and worker1's 5.
    expect(sharedVisibleMaxQueue([0, 1], QueueSampleIndex.fromRecordMap(s), 90, 160)).toBe(9);
    // Empty window still floors at 1.
    expect(sharedVisibleMaxQueue([0, 1], QueueSampleIndex.fromRecordMap(s), 1000, 2000)).toBeGreaterThanOrEqual(1);
  });
});

// ── Click resolution ───────────────────────────────────────

function span(
  spanId: string,
  start: number,
  end: number,
  workerId: number,
  parentSpanId: string | null = null,
): TracingSpan {
  return {
    start,
    end,
    spanId,
    spanName: `span-${spanId}`,
    fields: {},
    parentSpanId,
    segments: [{ start, end, workerId }],
    activeNs: end - start,
    depth: parentSpanId ? 1 : 0,
    taskId: null,
  };
}

describe("resolveLaneClick", () => {
  const polls = [poll(0, 100, 42), poll(200, 300, 7)];
  // Parent's segment ran on ANOTHER worker at this instant, so the
  // containing-span lookup on worker 0 finds the child; the ancestor walk
  // then re-adds the parent (its [start,end] still contains ns).
  const child = span("c", 10, 90, 0, "p");
  const parent = span("p", 0, 100, 1, null);
  const allSpans = [parent, child];
  const spanById = new Map(allSpans.map((s) => [s.spanId, s]));

  it("selects the poll's task and highlights the outermost containing span", () => {
    const r = resolveLaneClick({
      workerId: 0,
      ns: 50,
      polls,
      allSpans,
      spanById,
      currentSelectedTaskId: null,
    });
    expect(r.selectedTaskId).toBe(42);
    expect(r.spanFocus?.spanId).toBe("p"); // outermost ancestor still containing 50
    expect(r.spanFocus?.chain.has("c")).toBe(true);
    expect(r.spanFocus?.chain.has("p")).toBe(true);
    // The task is the click's target: highlight the span chain but never grant
    // span-PANEL focus (the Span tab / spans-track label) - issue #828.
    expect(r.focusedSpanId).toBeNull();
    expect(r.clearPinnedEvent).toBe(true);
    expect(r.toggledOff).toBe(false);
  });

  it("re-clicking the selected task toggles the whole selection off", () => {
    const r = resolveLaneClick({
      workerId: 0,
      ns: 50,
      polls,
      allSpans,
      spanById,
      currentSelectedTaskId: 42,
    });
    expect(r.selectedTaskId).toBeNull();
    expect(r.spanFocus).toBeNull();
    expect(r.focusedSpanId).toBeNull();
    expect(r.toggledOff).toBe(true);
  });

  // Issue #938: a click that leaves nothing selected also drops the
  // "All from spawn" pin; a click that selects a task keeps it.
  it("asks to clear the spawn pin when the click selects nothing", () => {
    const empty = resolveLaneClick({
      workerId: 0,
      ns: 150,
      polls,
      allSpans: [],
      spanById: new Map(),
      currentSelectedTaskId: 42,
    });
    expect(empty.selectedTaskId).toBeNull();
    expect(empty.clearSpawnPin).toBe(true);

    const toggledOff = resolveLaneClick({
      workerId: 0,
      ns: 50,
      polls,
      allSpans,
      spanById,
      currentSelectedTaskId: 42,
    });
    expect(toggledOff.toggledOff).toBe(true);
    expect(toggledOff.clearSpawnPin).toBe(true);

    const other = resolveLaneClick({
      workerId: 0,
      ns: 250,
      polls,
      allSpans: [],
      spanById: new Map(),
      currentSelectedTaskId: 42,
    });
    expect(other.selectedTaskId).toBe(7);
    expect(other.clearSpawnPin).toBe(false);
  });

  it("keeps the spawn pin when a poll gap still focuses a containing span", () => {
    // ns 150 is between the polls (no task) but inside span "p" on worker 0.
    const gap = resolveLaneClick({
      workerId: 0,
      ns: 150,
      polls,
      allSpans: [span("p", 0, 200, 0, null)],
      spanById: new Map([["p", span("p", 0, 200, 0, null)]]),
      currentSelectedTaskId: 42,
    });
    expect(gap.selectedTaskId).toBeNull();
    expect(gap.spanFocus?.spanId).toBe("p");
    expect(gap.clearSpawnPin).toBe(false);
  });

  it("opens Poll Detail only when the poll carries CPU or sched samples", () => {
    const withSamples = poll(0, 100, 42);
    withSamples.cpuSamples = [{ timestamp: 50 } as never];
    const r = resolveLaneClick({
      workerId: 0,
      ns: 50,
      polls: [withSamples],
      allSpans: [],
      spanById: new Map(),
      currentSelectedTaskId: null,
    });
    expect(r.openStackFor).toBe(withSamples);

    const bare = resolveLaneClick({
      workerId: 0,
      ns: 250,
      polls,
      allSpans: [],
      spanById: new Map(),
      currentSelectedTaskId: null,
    });
    expect(bare.openStackFor).toBeNull();
  });
});

// ── Hover assembly ─────────────────────────────────────────────────

describe("assembleLaneHover", () => {
  it("reports polling state with task, sample counts and clickable-stack", () => {
    const p = poll(0, 100, 0x1a);
    p.cpuSamples = [{ timestamp: 10 } as never, { timestamp: 20 } as never];
    p.spawnLoc = "src/main.rs:10";
    const lane: WorkerLane = { ...emptyLane(), polls: [p] };
    const data = assembleLaneHover({
      workerId: 2,
      ns: 50,
      spans: lane,
      allSpans: [],
      queueSamples: [{ t: 40, global: 3 }],
      localQueueSamples: localSlice([{ t: 40, local: 1 }]),
      activeTaskSamples: [{ t: 0, count: 5 }],
      blockInPlaceGaps: [],
      hasCpuTime: true,
      hasSchedWait: true,
      hasTaskTracking: true,
      hasLocalQueueDepth: true,
    });
    expect(data.state).toBe("polling");
    expect(data.poll?.taskId).toBe(0x1a);
    expect(data.poll?.cpuSampleCount).toBe(2);
    expect(data.poll?.spawnLoc).toBe("src/main.rs:10");
    expect(data.hasClickableStack).toBe(true);
    expect(data.globalQueue).toBe(3);
    expect(data.localQueue).toBe(1);
    expect(data.activeTaskCount).toBe(5);
  });

  // Task ids and queue depth are independent capabilities: a reduced-fidelity
  // trace still carries task ids on its poll spans.
  it("keeps the task id when only queue depth is unavailable", () => {
    const p = poll(0, 100, 0x2b);
    const lane: WorkerLane = { ...emptyLane(), polls: [p] };
    const data = assembleLaneHover({
      workerId: 1,
      ns: 50,
      spans: lane,
      allSpans: [],
      queueSamples: [{ t: 40, global: 3 }],
      localQueueSamples: localSlice([{ t: 40, local: 0 }]),
      activeTaskSamples: [],
      blockInPlaceGaps: [],
      hasCpuTime: true,
      hasSchedWait: true,
      hasTaskTracking: true,
      hasLocalQueueDepth: false,
    });
    expect(data.poll?.taskId).toBe(0x2b);
    // The 0 on the wire is a sentinel, not a measurement.
    expect(data.localQueue).toBeNull();
    // Global queue has a stable source, so it survives.
    expect(data.globalQueue).toBe(3);
  });

  it("reports parked state with kernel sched delay", () => {
    const lane: WorkerLane = {
      ...emptyLane(),
      parks: [{ start: 0, end: 500, schedWait: 250 }],
    };
    const data = assembleLaneHover({
      workerId: 0,
      ns: 100,
      spans: lane,
      allSpans: [],
      queueSamples: [],
      localQueueSamples: localSlice([]),
      activeTaskSamples: [],
      blockInPlaceGaps: [],
      hasCpuTime: false,
      hasSchedWait: true,
      hasTaskTracking: false,
      hasLocalQueueDepth: false,
    });
    expect(data.state).toBe("parked");
    expect(data.parkDurationNs).toBe(500);
    expect(data.kernelSchedDelayNs).toBe(250);
    expect(data.hasClickableStack).toBe(false);
  });
});

// ── Spawn-scope tint ──────────────────────────────────────────────────────

const SPAWN_SCOPE_VIOLET = "#9575cd";
const SELECTED_YELLOW = "#ffeb3b";

describe("renderLanes: spawn-scope tint", () => {
  // Poll-band geometry for a single 60px lane (LANE_REF_H reference, sf = 1),
  // so the assertions ignore the lane background, rail and divider fills.
  const BAND_TOP = 10;
  const BAND_H = 20;
  const inBand = (r: FillRectCall): boolean => r.y === BAND_TOP && r.h === BAND_H;

  function renderScoped(over: Partial<LanesRenderInput>, polls: PollSpan[], drawW = 200) {
    const rec = recordingCtx();
    renderLanes(
      rec.ctx,
      baseInput({ workerSpans: { 0: { ...emptyLane(), polls } }, ...over }),
      { time: layout(0, 1000, drawW), height: 60 },
    );
    return rec;
  }

  it("tints the siblings but leaves the selected task's yellow on top", () => {
    // Task 1 is selected AND a member of its own spawn-location group.
    const rec = renderScoped(
      { selectedTaskId: 1, spawnScopeTaskIds: new Set([1, 2]) },
      [poll(0, 100, 1), poll(400, 500, 2), poll(800, 900, 3)],
    );
    const violet = rec.fillRectCalls.filter((r) => r.fill === SPAWN_SCOPE_VIOLET);
    // Only task 2: the selected task is excluded, task 3 is not a sibling.
    expect(violet).toHaveLength(1);

    // The selected task's poll sits at x=0; nothing violet covers it, and its
    // yellow is the last fill painted there.
    expect(violet.every((r) => r.x > 0)).toBe(true);
    const atZero = rec.fillRectCalls.filter((r) => inBand(r) && r.x === 0);
    expect(atZero.at(-1)!.fill).toBe(SELECTED_YELLOW);
  });

  it("still tints every sibling when nothing is selected", () => {
    const rec = renderScoped({ selectedTaskId: null, spawnScopeTaskIds: new Set([1, 2]) }, [
      poll(0, 100, 1),
      poll(400, 500, 2),
    ]);
    expect(rec.fillRectCalls.filter((r) => r.fill === SPAWN_SCOPE_VIOLET)).toHaveLength(2);
  });

  it("coalesces the tint instead of one fillRect per sibling poll", () => {
    const n = 100_000;
    const polls: PollSpan[] = [];
    for (let i = 0; i < n; i++) polls.push(poll(i, i + 1, 2));
    const rec = recordingCtx();
    renderLanes(
      rec.ctx,
      baseInput({
        workerSpans: { 0: { ...emptyLane(), polls } },
        spawnScopeTaskIds: new Set([2]),
        viewStart: 0,
        viewEnd: n,
      }),
      { time: layout(0, n, 200), height: 60 },
    );
    // Contiguous same-colour bars collapse into a handful of runs, not 100k.
    const violet = rec.fillRectCalls.filter((r) => r.fill === SPAWN_SCOPE_VIOLET);
    expect(violet.length).toBeGreaterThan(0);
    expect(violet.length).toBeLessThan(10);
  });
});
