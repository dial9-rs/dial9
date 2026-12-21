// Tests for the issues-rail controller. The lit-html rail markup is exercised
// in the browser (no DOM env here); this suite pins the `n`/`p` stepping wiring
// that dispatches into the store - the store-side of the keyboard nav.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
import { beforeAll, describe, expect, it } from "vitest";
import { parseTraceBuffer } from "../../lib/trace/index.js";
import type { ParsedTrace } from "../../types/trace.js";
import type { KeyEventLike, KeyBinding } from "../../lib/interact/keyboard.js";
import { createViewerStore } from "./store.js";
import type { ViewerStore } from "../../store/store.js";
import {
  clampColWidth,
  clampRailWidth,
  createIssuesRail,
} from "./issues-rail.js";
import {
  derivePoiViewModel,
  poiAnchor,
  poiIndexForAnchor,
  poiJump,
  poiSourceFor,
  poisForFilter,
} from "./poi.js";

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
});

/** A store with the demo trace resident and the viewport fitted. */
function loadedStore(): ViewerStore {
  const store = createViewerStore({ scheduler: () => {} });
  store.update("trace", { trace });
  const minTs = trace.minTs ?? 0;
  const maxTs = trace.maxTs ?? 0;
  store.update("viewport", { minTs, maxTs, viewStart: minTs, viewEnd: maxTs });
  return store;
}

const FAKE_KEY: KeyEventLike = {
  key: "",
  ctrlKey: false,
  metaKey: false,
  altKey: false,
  shiftKey: false,
  target: null,
  defaultPrevented: false,
  preventDefault: () => {},
};

function binding(bindings: readonly KeyBinding[], key: string): KeyBinding {
  const b = bindings.find((x) => x.key === key);
  if (b === undefined) throw new Error(`no binding for ${key}`);
  return b;
}

describe("issues-rail n/p stepping", () => {
  it("`n` from nothing-selected lands on the first POI and moves the view", () => {
    const store = loadedStore();
    const rail = createIssuesRail(store);
    const before = store.getState().viewport;

    const consumed = binding(rail.keyBindings, "n").onKey(FAKE_KEY);

    const st = store.getState();
    expect(consumed).toBe(true); // there are sched POIs, so the key is consumed
    expect(st.poi.index).toBe(0);
    // Centering on a POI narrows/moves the view off the full extent.
    const moved =
      st.viewport.viewStart !== before.viewStart ||
      st.viewport.viewEnd !== before.viewEnd;
    expect(moved).toBe(true);
  });

  it("`n` advances and `p` retreats through the list", () => {
    const store = loadedStore();
    const rail = createIssuesRail(store);
    const n = binding(rail.keyBindings, "n");
    const p = binding(rail.keyBindings, "p");

    n.onKey(FAKE_KEY);
    expect(store.getState().poi.index).toBe(0);
    n.onKey(FAKE_KEY);
    expect(store.getState().poi.index).toBe(1);
    p.onKey(FAKE_KEY);
    expect(store.getState().poi.index).toBe(0);
  });

  it("opens the full backing poll when stepping to a sampled issue", () => {
    const store = loadedStore();
    store.update("poi", { filter: "cpu-sampled" });
    const rail = createIssuesRail(store);

    expect(binding(rail.keyBindings, "n").onKey(FAKE_KEY)).toBe(true);

    const state = store.getState();
    const poll = state.selection.pollDetail;
    expect(poll).not.toBeNull();
    expect(poll?.taskId).toBe(state.selection.selectedTaskId);
    expect(poll).toHaveProperty("spawnLocId");
    expect(
      (poll?.cpuSamples?.length ?? 0) + (poll?.schedSamples?.length ?? 0),
    ).toBeGreaterThan(0);
  });

  it("boxes the period when stepping to a descheduled-worker issue", () => {
    const store = loadedStore();
    store.update("poi", { filter: "off-cpu-active" });
    const rail = createIssuesRail(store);

    expect(binding(rail.keyBindings, "n").onKey(FAKE_KEY)).toBe(true);

    const state = store.getState();
    const box = state.selection.highlight;
    // The lanes draw no bar for an awake-but-descheduled stretch, so without
    // the box the jump moves the viewport and marks nothing.
    expect(box).not.toBeNull();
    expect(box!.endNs).toBeGreaterThan(box!.startNs);
    // And the view frames the period rather than a multiple of it.
    expect(state.viewport.viewStart).toBeLessThanOrEqual(box!.startNs);
    expect(state.viewport.viewEnd).toBeGreaterThanOrEqual(box!.endNs);
    expect(state.viewport.viewEnd - state.viewport.viewStart).toBeLessThan(
      (box!.endNs - box!.startNs) * 2 + 1e6,
    );
  });

  it("drops a previous box when stepping to an issue the lanes already draw", () => {
    const store = loadedStore();
    store.update("selection", {
      highlight: {
        startNs: 1, endNs: 2, worker: 0,
        source: { kind: "off-cpu-active", severityNs: 1 },
      },
    });
    store.update("poi", { filter: "cpu-sampled" });
    const rail = createIssuesRail(store);

    expect(binding(rail.keyBindings, "n").onKey(FAKE_KEY)).toBe(true);

    expect(store.getState().selection.highlight).toBeNull();
  });

  it("declines (returns false) when no trace is loaded - the key falls through", () => {
    const store = createViewerStore({ scheduler: () => {} });
    const rail = createIssuesRail(store);
    expect(binding(rail.keyBindings, "n").onKey(FAKE_KEY)).toBe(false);
    expect(binding(rail.keyBindings, "p").onKey(FAKE_KEY)).toBe(false);
  });

  it("a POI jump clears a stale span-panel focus (task is the new selection)", () => {
    const store = loadedStore();
    store.update("selection", {
      focusedSpanId: "stale",
      spanFocus: { spanId: "stale", chain: new Set(["stale"]) },
    });
    const rail = createIssuesRail(store);

    binding(rail.keyBindings, "n").onKey(FAKE_KEY);

    const sel = store.getState().selection;
    expect(sel.focusedSpanId).toBeNull();
    expect(sel.spanFocus).toBeNull();
  });
});

/** The rail's list in display order, as it renders for `state`. */
function railList(state: ReturnType<ViewerStore["getState"]>) {
  return derivePoiViewModel(trace, state.poi, state.viewport.minTs).sorted;
}

describe("issues-rail jumps from the toolbar's red flags", () => {
  it("lists the detector in the rail's own sort and frames + selects one occurrence", () => {
    const store = loadedStore();
    store.update("poi", { railTab: "tasks", filter: "sched", sortKey: "time", sortDir: "asc" });
    const rail = createIssuesRail(store);
    const occurrences = poisForFilter(poiSourceFor(trace), "long-poll");
    const target = occurrences[2]!;

    rail.jumpToOccurrence("long-poll", target);

    const st = store.getState();
    // A rail-row click never re-sorts, so neither does this.
    expect(st.poi).toMatchObject({
      railTab: "issues",
      filter: "long-poll",
      sortKey: "time",
      sortDir: "asc",
    });
    expect(railList(st)[st.poi.index]).toBe(target);
    const jump = poiJump(target, st.viewport);
    expect(st.viewport.viewStart).toBe(jump.viewStart);
    expect(st.viewport.viewEnd).toBe(jump.viewEnd);
    expect(st.viewport.viewStart).toBeLessThanOrEqual(target.span.start);
    expect(st.viewport.viewEnd).toBeGreaterThanOrEqual(target.span.end);
    expect(st.selection.selectedTaskId).toBe(jump.selectedTaskId);
  });

  it("finds the occurrence by its anchor when the rail holds a different-length list", () => {
    const store = loadedStore();
    // A worst-10 rail is its own detector run, so its entries are different
    // objects from the toolbar's worst-50 ones.
    store.update("poi", { worstN: 10 });
    const rail = createIssuesRail(store);
    const target = poisForFilter(poiSourceFor(trace), "long-poll", undefined, 50)[3]!;
    expect(railList(store.getState()).includes(target)).toBe(false);

    rail.jumpToOccurrence("long-poll", target);

    const st = store.getState();
    const selected = railList(st)[st.poi.index]!;
    expect(selected).toMatchObject({
      type: target.type,
      worker: target.worker,
      time: target.time,
    });
    expect(selected.span.start).toBe(target.span.start);
  });

  it("only lists the detector when the occurrence is not in the rail", () => {
    const store = loadedStore();
    const rail = createIssuesRail(store);
    // A real current selection and view, from an earlier jump.
    rail.jumpToOccurrence("wake-delay", poisForFilter(poiSourceFor(trace), "wake-delay")[0]!);
    store.update("poi", { sortKey: "time", sortDir: "asc" });
    const before = store.getState();
    expect(before.selection.selectedTaskId).not.toBeNull();
    const stray = { ...poisForFilter(poiSourceFor(trace), "long-poll")[0]!, time: -1 };

    rail.jumpToOccurrence("long-poll", stray);

    const st = store.getState();
    expect(poiIndexForAnchor(railList(st), poiAnchor(stray))).toBe(-1);
    expect(st.poi).toMatchObject({
      railTab: "issues",
      filter: "long-poll",
      sortKey: "time",
      sortDir: "asc",
      index: -1,
    });
    expect(st.viewport).toEqual(before.viewport);
    expect(st.selection.selectedTaskId).toBe(before.selection.selectedTaskId);
    expect(st.selection.pollDetail).toBe(before.selection.pollDetail);
  });

  it("showInRail lists the detector (worst first by default) without moving the view", () => {
    const store = loadedStore();
    store.update("poi", { railTab: "tasks", filter: "sched", index: 3 });
    const rail = createIssuesRail(store);
    const before = store.getState().viewport;

    rail.showInRail("wake-delay");

    const st = store.getState();
    expect(st.poi).toMatchObject({
      railTab: "issues",
      filter: "wake-delay",
      sortKey: "duration",
      sortDir: "desc",
      index: -1,
    });
    expect(st.viewport).toEqual(before);
    const worst = poisForFilter(poiSourceFor(trace), "wake-delay", undefined, 1)[0]!;
    expect(railList(st)[0]).toMatchObject({ time: worst.time, worker: worst.worker });
  });

  it("showInRail keeps the rail's sort", () => {
    const store = loadedStore();
    store.update("poi", { sortKey: "time", sortDir: "asc" });
    const rail = createIssuesRail(store);

    rail.showInRail("wake-delay");

    const st = store.getState();
    expect(st.poi).toMatchObject({ filter: "wake-delay", sortKey: "time", sortDir: "asc" });
    const times = railList(st).map((p) => p.time);
    expect(times.length).toBeGreaterThan(1);
    expect(times).toEqual([...times].sort((a, b) => a - b));
  });
});

describe("rail width clamp (resize drag bounds)", () => {
  it("clamps below the minimum usable table width", () => {
    expect(clampRailWidth(50, 1200)).toBe(220);
  });

  it("passes through an in-bounds width, rounded to whole px", () => {
    expect(clampRailWidth(420, 1200)).toBe(420);
    expect(clampRailWidth(300.6, 1200)).toBe(301);
  });

  it("caps at 60% of the viewport so the track column stays usable", () => {
    expect(clampRailWidth(2000, 1200)).toBe(720);
  });
});

describe("column width clamp (per-column resize bounds, both rail tables)", () => {
  it("floors at the column header's measured width so the label never clips", () => {
    expect(clampColWidth(10, 64)).toBe(64);
    expect(clampColWidth(100, 64)).toBe(100);
    expect(clampColWidth(63.4, 20)).toBe(63);
  });

  it("keeps the absolute floor when the header measure is degenerate", () => {
    expect(clampColWidth(4, 0)).toBe(24);
    expect(clampColWidth(4, Number.NaN)).toBe(24);
    expect(clampColWidth(4, -10)).toBe(24);
  });
});
