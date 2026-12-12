// Tests for the POI / issues-rail model.
//
// The headline check is the rail-count contract: with the demo trace, the
// default filter ("sched") and worst-first, the derived rail lists exactly the
// independently computed count. We verify it by re-deriving the
// detector pipeline (buildWorkerSpans -> computeSchedulingDelays ->
// filterPointsOfInterest) and asserting the model's count equals it, for every
// detector filter - so a wrong default filter, a dropped worst-first, or a
// mismatched worker set would fail here.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
import { beforeAll, describe, expect, it } from "vitest";
import {
  EVENT_TYPES,
  attachCpuSamples,
  buildWorkerSpans,
  computeSchedulingDelays,
  filterPointsOfInterest,
  parseTraceBuffer,
} from "../../lib/trace/index.js";
import type {
  ParsedTrace,
  ParkSpan,
  PointOfInterest,
  PointOfInterestType,
  PollSpan,
} from "../../types/trace.js";
import type { PoiSlice, ViewportSlice } from "../../types/state.js";
import {
  DEFAULT_SPAWN_DELAY_THRESHOLD_US,
  POI_FILTERS,
  incompleteNoteFor,
  RAIL_WINDOW,
  SPAWN_DELAY_THRESHOLD_MAX_US,
  SPAWN_DELAY_THRESHOLD_MIN_US,
  parseSpawnThresholdUs,
  railWindow,
  derivePoiViewModel,
  durationLabel,
  filterLabel,
  kindLabel,
  isPredicateFilter,
  parsePoiWorstN,
  peakValue,
  poiMatchCount,
  POI_WORST_N_ALL,
  POI_WORST_N_CHOICES,
  worstNLabel,
  redFlagLabel,
  redFlagSummary,
  POI_WORST_N_DEFAULT,
  highlightCaption,
  highlightSummary,
  poiJump,
  poisForFilter,
  poiSourceFor,
  relTimeLabel,
  severityOf,
  sortPois,
  stepIndex,
  valueNs,
  workerLabel,
} from "./poi.js";

const DEFAULT_POI: PoiSlice = {
  filter: "sched",
  spawnThresholdUs: DEFAULT_SPAWN_DELAY_THRESHOLD_US,
  worstN: POI_WORST_N_DEFAULT,
  sortKey: "duration",
  sortDir: "desc",
  index: -1,
  railTab: "issues",
  taskSort: "total",
  taskSortDir: "desc",
  taskIndex: -1,
};

let trace: ParsedTrace;

beforeAll(async () => {
  const fileBytes = readFileSync(
    fileURLToPath(new URL("../../../public/demo-trace.bin", import.meta.url)),
  );
  const raw =
    fileBytes[0] === 0x1f && fileBytes[1] === 0x8b
      ? new Uint8Array(gunzipSync(fileBytes))
      : new Uint8Array(fileBytes);
  trace = await parseTraceBuffer(raw);
  expect(trace.minTs).not.toBeNull();
});

/** Independently derive the TRUE detector match count for one filter - the
 *  population the rail's worst-N came from, which `onTotal` reports because the
 *  returned list is capped. */
function referenceCount(
  t: ParsedTrace,
  filter: PointOfInterestType,
  spawnDelayThresholdUs: number = DEFAULT_SPAWN_DELAY_THRESHOLD_US,
): number {
  const set = new Set<number>();
  for (const e of t.events) {
    if (e.eventType === EVENT_TYPES.QueueSample || e.eventType === EVENT_TYPES.WakeEvent) {
      continue;
    }
    set.add(e.workerId);
  }
  const workerIds = [...set].sort((a, b) => a - b);
  const spanResult = buildWorkerSpans(t.events, workerIds, t.maxTs ?? 0, t.blockInPlaceGaps);
  const workerSpans = spanResult.workerSpans;
  if (t.cpuSamples.length > 0) attachCpuSamples(t.cpuSamples, workerSpans);
  const schedDelays = computeSchedulingDelays(workerSpans, workerIds, spanResult.wakesByTask);
  // Derived independently: without them this would compare a live detector
  // against a disabled one.
  const hasWorkerCpuTime = workerIds.some((w) =>
    workerSpans[w]!.actives.some((a) => a.ratio > 0),
  );
  let matched = 0;
  filterPointsOfInterest(filter, workerSpans, workerIds, schedDelays, {
    hasSchedWait: t.hasSchedWait,
    sortByWorst: true,
    taskInstrumented: t.taskInstrumented,
    taskSpawnTimes: t.taskSpawnTimes,
    spawnDelayThresholdUs,
    hasWorkerCpuTime,
    onTotal: (n: number) => {
      matched = n;
    },
  });
  return matched;
}

describe("rail count contract", () => {
  it("lists the reference sched count at the default filter + worst-first", () => {
    const vm = derivePoiViewModel(trace, DEFAULT_POI, trace.minTs ?? 0);
    expect(vm.total).toBe(referenceCount(trace, "sched"));
    // The demo trace is expected to have scheduling delays (the "x/74" case).
    expect(vm.total).toBeGreaterThan(0);
  });

  it("matches the reference count for every detector filter", () => {
    for (const filter of POI_FILTERS) {
      const vm = derivePoiViewModel(trace, { ...DEFAULT_POI, filter }, trace.minTs ?? 0);
      expect(vm.total, `filter=${filter}`).toBe(referenceCount(trace, filter));
    }
  });

  it("the displayed sort never changes the count", () => {
    const base = derivePoiViewModel(trace, DEFAULT_POI, trace.minTs ?? 0);
    for (const sortKey of ["worker", "kind", "time", "duration"] as const) {
      for (const sortDir of ["asc", "desc"] as const) {
        const vm = derivePoiViewModel(trace, { ...DEFAULT_POI, sortKey, sortDir }, trace.minTs ?? 0);
        expect(vm.total).toBe(base.total);
        // `retained`, not `rows`: rows is a bounded window into the list.
        expect(vm.retained).toBe(base.retained);
        expect(vm.rows.length).toBe(Math.min(base.retained, RAIL_WINDOW));
      }
    }
  });

  it("lists the worst N of the matched population, and says which", () => {
    for (const worstN of POI_WORST_N_CHOICES) {
      const vm = derivePoiViewModel(trace, { ...DEFAULT_POI, worstN }, trace.minTs ?? 0);
      expect(vm.worstN, `worstN=${worstN}`).toBe(worstN);
      expect(vm.retained, `worstN=${worstN}`).toBe(Math.min(worstN, vm.total));
      // The count reported is the population, never the list length: "worst 10"
      // must not read as "found 10".
      expect(vm.total).toBe(referenceCount(trace, DEFAULT_POI.filter));
    }
  });

  it("a shorter list is a prefix of a longer one (same ranking, fewer rows)", () => {
    const wide = derivePoiViewModel(trace, { ...DEFAULT_POI, worstN: 200 }, trace.minTs ?? 0);
    const narrow = derivePoiViewModel(trace, { ...DEFAULT_POI, worstN: 10 }, trace.minTs ?? 0);
    expect(narrow.sorted).toEqual(wide.sorted.slice(0, narrow.sorted.length));
  });
});

describe("rail windowing", () => {
  it("formats at most RAIL_WINDOW rows however many points matched", () => {
    for (const filter of POI_FILTERS) {
      const vm = derivePoiViewModel(trace, { ...DEFAULT_POI, filter }, trace.minTs ?? 0);
      expect(vm.rows.length, `filter=${filter}`).toBeLessThanOrEqual(RAIL_WINDOW);
    }
  });

  it("reports the true match count even when the window is smaller", () => {
    const vm = derivePoiViewModel(trace, DEFAULT_POI, trace.minTs ?? 0);
    expect(vm.total).toBeGreaterThanOrEqual(vm.rows.length);
    expect(vm.retained).toBeGreaterThanOrEqual(vm.rows.length);
  });

  it("keeps every entry navigable, not just the formatted ones", () => {
    const vm = derivePoiViewModel(trace, DEFAULT_POI, trace.minTs ?? 0);
    expect(vm.sorted.length).toBe(vm.retained);
  });
});

describe("railWindow", () => {
  it("returns the whole list when it fits", () => {
    expect(railWindow(120, 5)).toEqual({ start: 0, end: 120 });
  });

  it("anchors from the start before anything is selected", () => {
    expect(railWindow(10_000, -1)).toEqual({ start: 0, end: RAIL_WINDOW });
  });

  it("centres on the cursor once it is past the first window", () => {
    const w = railWindow(10_000, 5_000);
    expect(w.end - w.start).toBe(RAIL_WINDOW);
    expect(5_000).toBeGreaterThanOrEqual(w.start);
    expect(5_000).toBeLessThan(w.end);
  });

  it("clamps at the end of the list rather than running past it", () => {
    const w = railWindow(10_000, 9_999);
    expect(w.end).toBe(10_000);
    expect(w.start).toBe(10_000 - RAIL_WINDOW);
  });

  it("always contains the cursor, wherever it is", () => {
    for (const i of [0, 1, 249, 250, 251, 4_000, 9_998, 9_999]) {
      const w = railWindow(10_000, i);
      expect(i, `index=${i}`).toBeGreaterThanOrEqual(w.start);
      expect(i, `index=${i}`).toBeLessThan(w.end);
    }
  });
});

describe("poiSourceFor memoization", () => {
  it("returns the same source object for the same trace (buildWorkerSpans once)", () => {
    expect(poiSourceFor(trace)).toBe(poiSourceFor(trace));
  });

  it("memoizes the per-filter detector list", () => {
    const source = poiSourceFor(trace);
    expect(poisForFilter(source, "sched")).toBe(poisForFilter(source, "sched"));
  });
});

describe("red-flag counts", () => {
  it("drops zero-count detectors from the summary chip", () => {
    const vm = derivePoiViewModel(trace, DEFAULT_POI, trace.minTs ?? 0);
    expect(vm.redFlags.every((r) => r.count > 0)).toBe(true);
    // sched has matches on the demo trace, so it must appear.
    expect(vm.redFlags.some((r) => r.type === "sched")).toBe(true);
  });

  it("re-counts spawn delays at the rail's threshold, not the default", () => {
    const at = (spawnThresholdUs: number): number =>
      derivePoiViewModel(
        trace,
        { ...DEFAULT_POI, filter: "spawn-delay", spawnThresholdUs },
        trace.minTs ?? 0,
      ).redFlags.find((r) => r.type === "spawn-delay")?.count ?? 0;
    expect(at(0)).toBeGreaterThan(at(1e6));
  });
});

describe("zero-severity points are not points of interest", () => {
  it("drops parks the kernel delayed for 0ns", () => {
    const source = poiSourceFor(trace);
    const all = poisForFilter(source, "sched", DEFAULT_SPAWN_DELAY_THRESHOLD_US, POI_WORST_N_ALL);
    expect(all.length).toBeGreaterThan(0);
    // The demo trace has 8,194 parks but only 148 real waits: a 0ns delay is
    // not a delay, and without this the list is 98% non-events.
    for (const poi of all) expect(poi.value).toBeGreaterThan(0);
    expect(all.length).toBeLessThan(8_194);
  });

  it("every ranked detector reports only nonzero severity", () => {
    const source = poiSourceFor(trace);
    for (const filter of POI_FILTERS) {
      if (isPredicateFilter(filter)) continue;
      const list = poisForFilter(source, filter, DEFAULT_SPAWN_DELAY_THRESHOLD_US, POI_WORST_N_ALL);
      const zeros = list.filter((p) => p.value <= 0);
      expect(zeros.map((p) => p.type), `${filter} listed zero-severity points`).toEqual([]);
    }
  });

  it("the excluded points leave the true count too, not just the list", () => {
    const source = poiSourceFor(trace);
    const total = poiMatchCount(source, "sched", DEFAULT_SPAWN_DELAY_THRESHOLD_US, POI_WORST_N_ALL);
    const all = poisForFilter(source, "sched", DEFAULT_SPAWN_DELAY_THRESHOLD_US, POI_WORST_N_ALL);
    // Otherwise "of N" would still be counting the non-events.
    expect(total).toBe(all.length);
  });
});

describe("the denominator, and showing everything", () => {
  const vm = (over: Partial<PoiSlice>): ReturnType<typeof derivePoiViewModel> =>
    derivePoiViewModel(trace, { ...DEFAULT_POI, ...over }, trace.minTs ?? 0);

  it("hides 'of N' for a detector that ranks the whole population", () => {
    // "worst 50 of 56,125" reads as 56,125 problems; it is just the poll count.
    const v = vm({ filter: "long-poll", worstN: 50 });
    expect(v.total).toBeGreaterThan(v.retained);
    expect(v.showTotal).toBe(false);
  });

  it("shows 'of N' for a detector that genuinely narrowed the population", () => {
    const v = vm({ filter: "uninstrumented", worstN: 50 });
    expect(v.total).toBeGreaterThan(v.retained);
    expect(v.showTotal).toBe(true);
  });

  it("lists everything when 'all' fits under the ceiling", () => {
    const v = vm({ filter: "spawn-delay", worstN: POI_WORST_N_ALL });
    expect(v.retained).toBe(v.total);
    expect(v.cappedAtCeiling).toBe(false);
    // Nothing was withheld, so there is no denominator to print.
    expect(v.showTotal).toBe(false);
  });

  it("'all' reaches past the fixed choices", () => {
    const capped = vm({ filter: "long-poll", worstN: 200 });
    const all = vm({ filter: "long-poll", worstN: POI_WORST_N_ALL });
    expect(all.retained).toBeGreaterThan(capped.retained);
    expect(all.retained).toBe(Math.min(all.total, POI_WORST_N_ALL));
  });

  it("says so when 'all' hits the ceiling", () => {
    const v = vm({ filter: "long-poll", worstN: POI_WORST_N_ALL });
    if (v.total > POI_WORST_N_ALL) {
      expect(v.cappedAtCeiling).toBe(true);
      expect(v.showTotal).toBe(true);
    } else {
      expect(v.cappedAtCeiling).toBe(false);
    }
  });

  it("offers 'all' as a choice and labels it", () => {
    expect(POI_WORST_N_CHOICES).toContain(POI_WORST_N_ALL);
    expect(worstNLabel(POI_WORST_N_ALL)).toBe("all");
    expect(worstNLabel(10)).toBe("worst 10");
    expect(parsePoiWorstN(String(POI_WORST_N_ALL))).toBe(POI_WORST_N_ALL);
  });
});

describe("red-flag summary (the toolbar chip)", () => {
  const summary = (): ReturnType<typeof redFlagSummary> =>
    redFlagSummary(poiSourceFor(trace), DEFAULT_SPAWN_DELAY_THRESHOLD_US);

  it("reports the WORST value for a ranked detector, never its population", () => {
    const longPoll = summary().find((r) => r.type === "long-poll");
    expect(longPoll).toBeDefined();
    expect(longPoll!.counted).toBe(false);
    // The regression this pins: with no cutoff, "long-poll" matches every poll
    // in the trace, so rendering its COUNT read as "56,125 problems" on a trace
    // whose polls are almost all microseconds.
    expect(longPoll!.count).toBe(
      poiMatchCount(poiSourceFor(trace), "long-poll", DEFAULT_SPAWN_DELAY_THRESHOLD_US),
    );
    expect(redFlagLabel(longPoll!)).toMatch(/^worst long poll /);
    expect(redFlagLabel(longPoll!)).not.toContain(String(longPoll!.count));
  });

  it("keeps the count for a predicate detector, whose count is a real fact", () => {
    for (const type of ["cpu-sampled", "uninstrumented"] as const) {
      const flag = summary().find((r) => r.type === type);
      if (flag === undefined) continue;
      expect(flag.counted, type).toBe(true);
      expect(redFlagLabel(flag), type).toContain(String(flag.count));
    }
  });

  it("classifies every detector as ranked or predicate", () => {
    for (const type of POI_FILTERS) {
      expect(typeof isPredicateFilter(type), type).toBe("boolean");
    }
    expect(isPredicateFilter("long-poll")).toBe(false);
    expect(isPredicateFilter("sched")).toBe(false);
    expect(isPredicateFilter("wake-delay")).toBe(false);
    expect(isPredicateFilter("spawn-delay")).toBe(false);
    expect(isPredicateFilter("uninstrumented")).toBe(true);
    expect(isPredicateFilter("cpu-sampled")).toBe(true);
  });

  it("drops a detector with no matches at all", () => {
    for (const flag of summary()) expect(flag.count).toBeGreaterThan(0);
  });

  it("carries the worst severity of the ranked list it summarizes", () => {
    const source = poiSourceFor(trace);
    const sched = summary().find((r) => r.type === "sched");
    const worstRow = poisForFilter(source, "sched", DEFAULT_SPAWN_DELAY_THRESHOLD_US, 1)[0];
    expect(sched!.worstNs).toBe(valueNs(worstRow!));
  });
});

describe("spawn-delay threshold", () => {
  const vmAt = (spawnThresholdUs: number): ReturnType<typeof derivePoiViewModel> =>
    derivePoiViewModel(
      trace,
      { ...DEFAULT_POI, filter: "spawn-delay", spawnThresholdUs },
      trace.minTs ?? 0,
    );

  it("matches the reference detector count at each threshold", () => {
    for (const t of [0, 250, 5_000]) {
      expect(vmAt(t).total, `threshold=${t}`).toBe(referenceCount(trace, "spawn-delay", t));
    }
  });

  it("narrows monotonically as the threshold rises", () => {
    const counts = [0, 100, 1_000, 100_000].map((t) => vmAt(t).total);
    for (let i = 1; i < counts.length; i++) {
      expect(counts[i]!, `step ${i}`).toBeLessThanOrEqual(counts[i - 1]!);
    }
    expect(counts[0]).toBeGreaterThan(0);
  });

  it("reports every listed delay above the configured floor", () => {
    const thresholdUs = 250;
    const offenders = vmAt(thresholdUs).sorted.filter((p) => p.value <= thresholdUs);
    expect(offenders).toEqual([]);
  });

  it("surfaces the live threshold and the trace's spawn-data availability", () => {
    const vm = vmAt(777);
    expect(vm.spawnThresholdUs).toBe(777);
    expect(vm.hasSpawnTimes).toBe(true);
  });

  it("caches per threshold: re-deriving the same value reuses the detector run", () => {
    const source = poiSourceFor(trace);
    const first = poisForFilter(source, "spawn-delay", 250);
    expect(poisForFilter(source, "spawn-delay", 250)).toBe(first);
    // A different threshold must NOT hand back the previous list.
    expect(poisForFilter(source, "spawn-delay", 0)).not.toBe(first);
  });
});

describe("incomplete-trace note", () => {
  const minTs = 1e9;
  const MAX = Number.MAX_VALUE;
  it("names the span inferred delays are limited to", () => {
    expect(incompleteNoteFor("wake-delay", { start: 1.1e9, end: 1.99e9 }, minTs)).toBe(
      "Wake delays are inferred only within +0.10s to +0.99s, where every worker's events are present. Outside it the trace is incomplete, so a wake or poll may be missing.",
    );
    expect(incompleteNoteFor("spawn-delay", { start: 1.1e9, end: 1.99e9 }, minTs)).toMatch(/^Spawn delays are inferred only within/);
  });

  it("names only the ragged edge", () => {
    expect(incompleteNoteFor("wake-delay", { start: -MAX, end: 1.5e9 }, minTs)).toMatch(/^Wake delays are inferred only before \+0\.50s,/);
    expect(incompleteNoteFor("wake-delay", { start: 1.5e9, end: MAX }, minTs)).toMatch(/^Wake delays are inferred only after \+0\.50s,/);
  });

  it("treats a head bound at or before the first event as open", () => {
    // The file opened before its first event: nothing in view is clipped.
    expect(incompleteNoteFor("wake-delay", { start: 0.99e9, end: 1.5e9 }, minTs)).toMatch(/^Wake delays are inferred only before \+0\.50s,/);
    expect(incompleteNoteFor("wake-delay", { start: 0.99e9, end: MAX }, minTs)).toBeNull();
  });

  it("says nothing is inferred when no span has every worker", () => {
    expect(incompleteNoteFor("wake-delay", { start: 2e9, end: 1.5e9 }, minTs)).toMatch(/^Wake delays are not inferred/);
    // A ragged head with an unseen listed worker and no file open.
    expect(incompleteNoteFor("wake-delay", { start: MAX, end: MAX }, minTs)).toMatch(/^Wake delays are not inferred/);
  });

  it("is absent for complete traces and for detectors that measure directly", () => {
    expect(incompleteNoteFor("wake-delay", null, minTs)).toBeNull();
    expect(incompleteNoteFor("long-poll", { start: 1e9, end: 1.99e9 }, minTs)).toBeNull();
  });
});

describe("parseSpawnThresholdUs", () => {
  it("clamps into the supported range", () => {
    expect(parseSpawnThresholdUs("250")).toBe(250);
    expect(parseSpawnThresholdUs("-5")).toBe(SPAWN_DELAY_THRESHOLD_MIN_US);
    expect(parseSpawnThresholdUs(String(SPAWN_DELAY_THRESHOLD_MAX_US * 10))).toBe(
      SPAWN_DELAY_THRESHOLD_MAX_US,
    );
  });

  it("rejects a blank or non-numeric value instead of reading it as zero", () => {
    expect(parseSpawnThresholdUs("")).toBeNull();
    expect(parseSpawnThresholdUs("   ")).toBeNull();
    expect(parseSpawnThresholdUs("abc")).toBeNull();
  });
});

// ── Pure-logic units (no trace needed) ───────────────────────────────────

function poll(start: number, end: number, taskId: number): PollSpan {
  return { start, end, taskId, spawnLocId: null, spawnLoc: null };
}
function park(start: number, end: number): ParkSpan {
  return { start, end };
}
function poi(
  type: PointOfInterestType,
  time: number,
  worker: number,
  value: number,
  span: PollSpan | ParkSpan,
  schedDelay?: PointOfInterest["schedDelay"],
): PointOfInterest {
  const base: PointOfInterest = { type, time, worker, value, span };
  return schedDelay ? { ...base, schedDelay } : base;
}

describe("sortPois", () => {
  const list: PointOfInterest[] = [
    poi("long-poll", 300, 1, 5, poll(300, 350, 10)),
    poi("long-poll", 100, 0, 20, poll(100, 200, 11)),
    poi("long-poll", 200, 2, 12, poll(200, 260, 12)),
  ];

  it("sorts by duration desc (worst-first) and asc", () => {
    expect(sortPois(list, "duration", "desc").map((p) => p.value)).toEqual([20, 12, 5]);
    expect(sortPois(list, "duration", "asc").map((p) => p.value)).toEqual([5, 12, 20]);
  });
  it("sorts by time and worker", () => {
    expect(sortPois(list, "time", "asc").map((p) => p.time)).toEqual([100, 200, 300]);
    expect(sortPois(list, "worker", "asc").map((p) => p.worker)).toEqual([0, 1, 2]);
  });
  it("does not mutate the input", () => {
    const before = list.map((p) => p.value);
    sortPois(list, "duration", "asc");
    expect(list.map((p) => p.value)).toEqual(before);
  });
});

describe("stepIndex (n/p semantics)", () => {
  it("lands on 0 from nothing-selected in either direction", () => {
    expect(stepIndex(5, -1, 1)).toBe(0);
    expect(stepIndex(5, -1, -1)).toBe(0);
  });
  it("steps and clamps at the ends", () => {
    expect(stepIndex(5, 2, 1)).toBe(3);
    expect(stepIndex(5, 4, 1)).toBe(4);
    expect(stepIndex(5, 0, -1)).toBe(0);
  });
  it("returns -1 for an empty list", () => {
    expect(stepIndex(0, -1, 1)).toBe(-1);
  });
});

describe("poiJump", () => {
  const vp: ViewportSlice = { viewStart: 0, viewEnd: 1e9, minTs: 0, maxTs: 1e9 };

  it("centers on a normal poll POI with 5x span / 30% left pad", () => {
    const p = poi("long-poll", 5e8, 1, 3, poll(5e8, 5e8 + 2e7, 7));
    const j = poiJump(p, vp);
    const viewDur = Math.max(2e7 * 5, 1e6);
    expect(j.viewStart).toBe(Math.max(0, 5e8 - viewDur * 0.3));
    expect(j.viewEnd).toBe(Math.min(1e9, j.viewStart + viewDur));
    expect(j.selectedTaskId).toBe(7); // poll POIs select their task
  });

  it("frames the wake->poll window and selects the delayed task", () => {
    const sd = {
      wakeTime: 4e8,
      pollTime: 4.5e8,
      delay: 5e7,
      taskId: 42,
      wakerTaskId: 1,
      worker: 0,
      poll: poll(4.5e8, 5e8, 42),
    };
    const p = poi("wake-delay", 4e8, 0, 500, sd.poll, sd);
    const j = poiJump(p, vp);
    expect(j.selectedTaskId).toBe(42);
    const padded = Math.max((5e8 - 4e8) * 3, 1e6);
    expect(j.viewStart).toBe(Math.max(0, 4e8 - padded * 0.2));
  });

  it("frames the spawn->first-poll window and selects the spawned task", () => {
    // time is the spawn; span is the first poll it waited for.
    const p = poi("spawn-delay", 4e8, 0, 1e5, poll(5e8, 5.2e8, 42));
    const j = poiJump(p, vp);
    expect(j.selectedTaskId).toBe(42);
    const padded = Math.max((5.2e8 - 4e8) * 3, 1e6);
    expect(j.viewStart).toBe(Math.max(0, 4e8 - padded * 0.2));
    expect(j.viewEnd).toBe(Math.min(1e9, j.viewStart + padded));
    // The point of the framing: both ends of the gap are on screen.
    expect(j.viewStart).toBeLessThanOrEqual(4e8);
    expect(j.viewEnd).toBeGreaterThanOrEqual(5.2e8);
  });

  it("selects no task for a park (sched) POI", () => {
    const p = poi("sched", 1e8, 0, 84e6, park(1e8, 1e8 + 84e6));
    expect(poiJump(p, vp).selectedTaskId).toBeNull();
  });

  // An active period spans many polls, so it names no single task.
  it("frames an off-cpu-active POI on its own span and selects no task", () => {
    const p = poi("off-cpu-active", 1e8, 0, 9e6, park(1e8, 1e8 + 1e7));
    const j = poiJump(p, vp);
    expect(j.selectedTaskId).toBeNull();
    // The period itself, padded 25% each side - not a multiple of it: at 5x a
    // 10ms period is a fifth of the window and nothing says which fifth.
    const pad = 1e7 * 0.25;
    expect(j.viewStart).toBe(1e8 - pad);
    expect(j.viewEnd).toBe(1e8 + 1e7 + pad);
    expect(j.viewEnd - j.viewStart).toBeLessThan(1e7 * 2);
  });

  it("boxes the off-cpu-active period, since the lanes draw no bar for it", () => {
    const p = poi("off-cpu-active", 1e8, 3, 9e6, park(1e8, 1e8 + 1e7));
    // Worker and severity ride along: the worker is what scopes the box to one
    // lane, and its edges are wall time, not the 9ms off-CPU.
    expect(poiJump(p, vp).highlight).toEqual({
      startNs: 1e8,
      endNs: 1e8 + 1e7,
      worker: 3,
      source: { kind: "off-cpu-active", severityNs: 9e6 },
    });
  });

  it("leaves POIs the lanes already draw unboxed", () => {
    const long = poi("long-poll", 5e8, 1, 3, poll(5e8, 5e8 + 2e7, 7));
    expect(poiJump(long, vp).highlight).toBeNull();
    const parked = poi("sched", 1e8, 0, 84e6, park(1e8, 1e8 + 84e6));
    expect(poiJump(parked, vp).highlight).toBeNull();
  });

  it("keeps a sub-millisecond off-cpu-active period inside a legible window", () => {
    const p = poi("off-cpu-active", 1e8, 0, 4e4, park(1e8, 1e8 + 5e4));
    const j = poiJump(p, vp);
    expect(j.viewEnd - j.viewStart).toBeGreaterThanOrEqual(1e6);
  });
});

describe("jump-marker wording", () => {
  const highlight = {
    startNs: 1_000_000_000 + 17_010_000,
    endNs: 1_000_000_000 + 34_020_000,
    worker: 0,
    source: { kind: "off-cpu-active" as const, severityNs: 1_410_000 },
  };

  it("names the worker and the severity, leaving the span to the measure bar", () => {
    // The box spans every lane, so nothing else says W0. The boxed duration is
    // omitted on purpose - the measuring bar states it one row above.
    expect(highlightCaption(highlight)).toBe("W0 · 1.41ms off-CPU");
  });

  it("drops the caption's severity claim to the share it really is", () => {
    const card = highlightSummary(highlight, 1_000_000_000);
    expect(card.title).toBe("W0 descheduled");
    expect(card.rows.map((r: { label: string }) => r.label)).toEqual(["window", "awake", "off-CPU"]);
    expect(card.rows[1]!.value).toBe("17ms");
    expect(card.rows[2]!.value).toBe("1.41ms (8.3%)");
  });

  it("reports the window as trace-relative offsets", () => {
    const card = highlightSummary(highlight, 1_000_000_000);
    expect(card.rows[0]!.value).toBe("+0.02s -> +0.03s");
  });

  it("prints no share for a zero-length span rather than NaN%", () => {
    const degenerate = { ...highlight, endNs: highlight.startNs };
    expect(highlightSummary(degenerate, 0).rows[2]!.value).toBe("1.41ms");
  });
});

describe("value + label formatting", () => {
  it("normalizes per-detector value units to ns", () => {
    expect(valueNs(poi("sched", 0, 0, 84e6, park(0, 1)))).toBe(84e6); // ns
    expect(valueNs(poi("long-poll", 0, 0, 5, poll(0, 1, 0)))).toBe(5e6); // ms->ns
    expect(valueNs(poi("wake-delay", 0, 0, 500, poll(0, 1, 0)))).toBe(500e3); // us->ns
    expect(valueNs(poi("spawn-delay", 0, 0, 500, poll(0, 1, 0)))).toBe(500e3); // us->ns
    expect(valueNs(poi("off-cpu-active", 0, 0, 9e6, park(0, 10e6)))).toBe(9e6);
  });
  it("labels worker / time columns in the mock format", () => {
    expect(workerLabel(1)).toBe("W1");
    expect(relTimeLabel(1.72e9, 0)).toBe("+1.72s");
    expect(relTimeLabel(0, 0)).toBe("+0.00s");
  });

  it("signs a negative offset properly (a spawn can precede minTs)", () => {
    expect(relTimeLabel(0, 1.2e7)).toBe("-0.01s");
    expect(relTimeLabel(0, 5e8)).toBe("-0.50s");
    // Rounds to zero -> "+0.00s", never the nonsense "+-0.00s"/"-0.00s".
    expect(relTimeLabel(0, 1.198e6)).toBe("+0.00s");
  });
  it("formats the duration column as a human duration", () => {
    expect(durationLabel(poi("long-poll", 0, 0, 61, poll(0, 1, 0)))).toContain("ms");
  });
  it("gives every filter a full label and a short kind label", () => {
    for (const f of POI_FILTERS) {
      expect(filterLabel(f).length).toBeGreaterThan(0);
      expect(kindLabel(f).length).toBeGreaterThan(0);
    }
  });
});

describe("severity tiers", () => {
  it("tiers by fraction of the list peak", () => {
    const list = [
      poi("long-poll", 0, 0, 100, poll(0, 1, 0)),
      poi("long-poll", 0, 0, 50, poll(0, 1, 0)),
      poi("long-poll", 0, 0, 10, poll(0, 1, 0)),
    ];
    const peak = peakValue(list);
    expect(severityOf(list[0]!, peak)).toBe("high");
    expect(severityOf(list[1]!, peak)).toBe("med");
    expect(severityOf(list[2]!, peak)).toBe("low");
  });
  it("is low when the peak is zero", () => {
    expect(severityOf(poi("sched", 0, 0, 0, park(0, 1)), 0)).toBe("low");
  });
});
