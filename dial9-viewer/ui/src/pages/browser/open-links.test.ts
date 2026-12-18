import { afterEach, describe, expect, it, vi } from "vitest";
import { mountActionsBar } from "./actions-bar.js";
import { createActions, type BrowserActions } from "./actions.js";
import type { BrowserEls } from "./dom.js";
import {
  createOpenLinks,
  effectiveProfileSelection,
  selectionScope,
} from "./open-links.js";
import { filterHostRows, toRows } from "./segments.js";
import { createBrowserStore } from "./state.js";
import type { HeatmapSegment } from "./state.js";

class FakeElement {
  disabled = false;
  textContent = "";
  value = "";

  addEventListener(): void {}
}

function segments(): HeatmapSegment[] {
  return [
    {
      key: "traces/2026-04-09/1910/api/host-a/boot/1000-0.bin.gz",
      size: 10,
      start: 100,
      end: 150,
      layout: "known",
      service: "api",
      host: "host-a",
      bootId: "boot",
    },
    {
      key: "traces/2026-04-09/1911/api/host-b/boot/1001-0.bin.gz",
      size: 20,
      start: 150,
      end: 200,
      layout: "known",
      service: "api",
      host: "host-b",
      bootId: "boot",
    },
  ];
}

function fakeEls(): BrowserEls {
  const el = () => new FakeElement();
  return {
    bucketInput: Object.assign(el(), { value: "trace-bucket" }),
    credsRegion: el(),
    rawSearchInput: el(),
    viewBtn: el(),
    cpuBtn: el(),
    healthBtn: el(),
    spansBtn: el(),
    selectionWarn: el(),
    selectionCount: el(),
  } as unknown as BrowserEls;
}

async function flushStore(): Promise<void> {
  await Promise.resolve();
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("effectiveProfileSelection", () => {
  it("falls back to every loaded segment and the full service extent", () => {
    const store = createBrowserStore();
    store.update("browse", {
      segments: segments(),
      fullDomain: { tMin: 100, tMax: 200 },
    });

    expect(effectiveProfileSelection(store.getState().browse)).toEqual({
      keys: segments().map((segment) => segment.key),
      bytes: 30,
      t0: 100,
      t1: 200,
    });
  });

  it("uses only focused segments overlapping the visible window", () => {
    const store = createBrowserStore();
    const loaded = segments();
    const rows = toRows(loaded);
    store.update("browse", {
      segments: loaded,
      rows: [rows.find((row) => row.host === "host-b")!],
      unfocusedRows: rows,
      domain: { tMin: 160, tMax: 180 },
      fullDomain: { tMin: 100, tMax: 200 },
    });
    expect(effectiveProfileSelection(store.getState().browse)).toEqual({
      keys: [loaded[1]!.key],
      bytes: 20,
      t0: 160,
      t1: 180,
    });

    store.update("browse", { domain: { tMin: 110, tMax: 120 } });
    expect(effectiveProfileSelection(store.getState().browse)).toBeNull();
  });

  it("prefers an explicit heatmap selection", () => {
    const store = createBrowserStore();
    const selection = {
      keys: [segments()[0]!.key],
      bytes: 10,
      t0: 110,
      t1: 120,
    };
    store.update("browse", {
      segments: segments(),
      fullDomain: { tMin: 100, tMax: 200 },
      selection,
    });

    expect(effectiveProfileSelection(store.getState().browse)).toBe(selection);
  });

  it("profiles only the hosts matching the filter", () => {
    const store = createBrowserStore();
    const loaded = segments();
    store.update("browse", {
      segments: loaded,
      allRows: toRows(loaded),
      rows: filterHostRows(toRows(loaded), "host-b"),
      hostFilter: "host-b",
      domain: { tMin: 100, tMax: 200 },
      fullDomain: { tMin: 100, tMax: 200 },
    });
    expect(effectiveProfileSelection(store.getState().browse)).toEqual({
      keys: [loaded[1]!.key],
      bytes: 20,
      t0: 100,
      t1: 200,
    });

    store.update("browse", { rows: [] });
    expect(effectiveProfileSelection(store.getState().browse)).toBeNull();
  });

  it("requires a trace selection when a filtered path has no recognized host identity", () => {
    const store = createBrowserStore();
    const loaded: HeatmapSegment[] = [{
      ...segments()[0]!,
      layout: "unknown",
      service: "",
      host: "traces/date/minute/service/region/host/boot",
      bootId: "",
    }];
    store.update("browse", {
      segments: loaded,
      rows: toRows(loaded),
      allRows: toRows(loaded),
      hostFilter: "host",
      domain: { tMin: 100, tMax: 200 },
      fullDomain: { tMin: 100, tMax: 200 },
    });
    expect(effectiveProfileSelection(store.getState().browse)).toBeNull();
    const selection = { keys: [loaded[0]!.key], bytes: 10, t0: 110, t1: 111 };
    store.update("browse", { selection });
    expect(effectiveProfileSelection(store.getState().browse)).toBe(selection);
  });
});

describe("profile links without a heatmap selection", () => {
  it.each([
    "2026-10-15/1200/api/host/boot/1792065600-0.bin.gz",
    "version=1/date=2026-10-15/service=api/time=1200/instance=host/boot=boot/1792065600-0.bin.gz",
  ])("preserves a recognized bucket-root scope from Raw: %s", (key) => {
    const open = vi.fn();
    vi.stubGlobal("window", { Dial9Creds: null, open });
    const store = createBrowserStore();
    store.update("ui", { tab: "raw" });
    store.update("form", { prefix: "unrelated-browse-prefix" });
    const links = createOpenLinks({
      store, els: fakeEls(), getSelectedKeys: () => [key], launchDiff: vi.fn(),
    });
    links.viewSelected();
    const url = new URL(String(open.mock.calls[0]![0]), "https://viewer.example/");
    expect(url.searchParams.has("s_prefix")).toBe(false);
    expect(url.searchParams.get("s_svc")).toBe("api");
    expect(url.searchParams.getAll("s_host")).toEqual(["host"]);
  });

  it("uses the Raw search prefix for an unrecognized Raw key layout", () => {
    const open = vi.fn();
    vi.stubGlobal("window", { Dial9Creds: null, open });
    const store = createBrowserStore();
    store.update("ui", { tab: "raw" });
    store.update("form", { prefix: "unrelated-browse-prefix" });
    const els = fakeEls();
    els.rawSearchInput.value = "other/traces";
    const key = "other/traces/2026-10-15/1200/api/region/host/boot/1792065600-0.bin.gz";
    const links = createOpenLinks({
      store, els, getSelectedKeys: () => [key], launchDiff: vi.fn(),
    });
    links.viewSelected();
    const url = new URL(String(open.mock.calls[0]![0]), "https://viewer.example/");
    expect(url.searchParams.get("s_prefix")).toBe("other/traces");
  });

  it("retains the searched prefix when selected keys use an unrecognized layout", () => {
    const open = vi.fn();
    vi.stubGlobal("window", { Dial9Creds: null, open });
    const store = createBrowserStore();
    const key = "team/traces/2026-10-15/1200/api/region/host/boot/1792065600-0.bin.gz";
    store.update("form", { prefix: "team/traces" });
    store.update("browse", {
      selection: { keys: [key], bytes: 10, t0: 1792065600, t1: 1792065660 },
    });
    const els = fakeEls();
    const links = createOpenLinks({
      store, els, getSelectedKeys: () => [key], launchDiff: vi.fn(),
    });
    links.viewSelected();
    const url = new URL(String(open.mock.calls[0]![0]), "https://viewer.example/");
    expect(url.searchParams.get("s_prefix")).toBe("team/traces");
    expect(selectionScope(store, els)?.get("prefix")).toBe("team/traces");
  });

  it("opens Flamegraph, Tokio Stats, and Spans over the loaded service", () => {
    const open = vi.fn();
    vi.stubGlobal("window", {
      Dial9Creds: null,
      open,
    });
    vi.stubGlobal("alert", vi.fn());

    const store = createBrowserStore();
    store.update("config", { aggregationEnabled: true });
    store.update("browse", {
      segments: segments(),
      fullDomain: { tMin: 100, tMax: 200 },
    });
    const links = createOpenLinks({
      store,
      els: fakeEls(),
      getSelectedKeys: () => [],
      launchDiff: vi.fn(),
    });

    links.viewCpuProfile();
    links.viewTokioStats();
    links.viewSpanExplorer();

    expect(open).toHaveBeenCalledTimes(3);
    for (const [url] of open.mock.calls) {
      const parsed = new URL(String(url), "https://viewer.example/");
      expect(parsed.searchParams.get("bucket")).toBe("trace-bucket");
      expect(parsed.searchParams.get("service")).toBe("api");
      expect(parsed.searchParams.get("start_ns")).toBe("100000000000");
      expect(parsed.searchParams.get("end_ns")).toBe("200000000000");
      // Every listed host is selected, so the link names none.
      expect(parsed.searchParams.getAll("host")).toEqual([]);
    }
    expect(String(open.mock.calls[0]![0])).toMatch(/^flamegraph\.html\?/);
    const flamegraph = new URL(String(open.mock.calls[0]![0]), "https://viewer.example/");
    expect(flamegraph.searchParams.get("api")).toBe("1");
    expect(String(open.mock.calls[1]![0])).toMatch(/^tokio_stats\.html\?/);
    expect(String(open.mock.calls[2]![0])).toMatch(/^span_explorer\.html\?/);
  });

  it.each([true, false])("restricts focused links to the host and visible time window (aggregation=%s)", (aggregationEnabled) => {
    const open = vi.fn();
    vi.stubGlobal("window", { Dial9Creds: null, open });
    const store = createBrowserStore();
    const loaded = segments();
    const rows = toRows(loaded);
    store.update("config", { aggregationEnabled });
    store.update("browse", {
      segments: loaded,
      rows,
      domain: { tMin: 160, tMax: 180 },
      fullDomain: { tMin: 100, tMax: 200 },
      selection: { keys: [loaded[0]!.key], bytes: 10, t0: 110, t1: 120 },
    });
    const actions = createActions(store, fakeEls());
    actions.focusHost(rows.find((row) => row.host === "host-b")!);
    actions.viewSelected();
    expect(open).not.toHaveBeenCalled();
    actions.viewCpuProfile();
    actions.viewTokioStats();
    actions.viewSpanExplorer();

    expect(open).toHaveBeenCalledTimes(3);
    for (const [url] of open.mock.calls) {
      const parsed = new URL(String(url), "https://viewer.example/");
      expect(parsed.searchParams.getAll("key")).not.toContain(loaded[0]!.key);
      if (!aggregationEnabled && parsed.pathname === "/flamegraph.html") {
        expect(parsed.searchParams.get("s_svc")).toBe("api");
        expect(parsed.searchParams.getAll("s_host")).toEqual(["host-b"]);
        expect(parsed.searchParams.get("s_from")).toBe("160");
        expect(parsed.searchParams.get("s_to")).toBe("180");
        continue;
      }
      expect(parsed.searchParams.get("service")).toBe("api");
      expect(parsed.searchParams.getAll("host")).toEqual(["host-b"]);
      expect(parsed.searchParams.get("start_ns")).toBe("160000000000");
      expect(parsed.searchParams.get("end_ns")).toBe("180000000000");
    }
  });

  it("shows the focused scope in the action bar and restores the service scope", async () => {
    const store = createBrowserStore();
    const els = fakeEls();
    const actions = createActions(store, els);
    mountActionsBar({ store, els, actions });
    const loaded = segments();
    const rows = toRows(loaded);
    store.update("browse", {
      segments: loaded,
      rows,
      domain: { tMin: 160, tMax: 180 },
      fullDomain: { tMin: 100, tMax: 200 },
    });
    actions.focusHost(rows.find((row) => row.host === "host-b")!);
    await flushStore();
    expect(els.selectionCount.textContent).toContain("Focused host · 1 segment");
    actions.showAllHosts();
    await flushStore();
    expect(els.selectionCount.textContent).toContain("Current service · 2 segments");
  });

  it("enables profile buttons while View Selected remains disabled", async () => {
    vi.stubGlobal("window", { Dial9Creds: null });
    const store = createBrowserStore();
    const els = fakeEls();
    mountActionsBar({
      store,
      els,
      actions: {
        viewSelected: vi.fn(),
        viewCpuProfile: vi.fn(),
        viewTokioStats: vi.fn(),
        viewSpanExplorer: vi.fn(),
      } as unknown as BrowserActions,
    });

    store.update("config", { aggregationEnabled: true });
    store.update("browse", {
      segments: segments(),
      fullDomain: { tMin: 100, tMax: 200 },
    });
    await flushStore();

    expect(els.viewBtn.disabled).toBe(true);
    expect(els.cpuBtn.disabled).toBe(false);
    expect(els.healthBtn.disabled).toBe(false);
    expect(els.spansBtn.disabled).toBe(false);
    expect(els.selectionCount.textContent).toContain("Current service");
  });
});

describe("host list in opened links", () => {
  const allKeys = segments().map((segment) => segment.key);

  function loadedStore() {
    const store = createBrowserStore();
    store.update("config", { aggregationEnabled: true });
    store.update("browse", { segments: segments(), fullDomain: { tMin: 100, tMax: 200 } });
    return store;
  }

  function linksFor(store: ReturnType<typeof createBrowserStore>, keys: string[] = []) {
    const open = vi.fn();
    vi.stubGlobal("window", { Dial9Creds: null, open });
    vi.stubGlobal("alert", vi.fn());
    const els = fakeEls();
    const links = createOpenLinks({ store, els, getSelectedKeys: () => keys, launchDiff: vi.fn() });
    const urls = () => open.mock.calls.map(([url]) => new URL(String(url), "https://viewer.example/"));
    return { links, els, urls };
  }

  it("names no host when a box covers every listed host", () => {
    const store = loadedStore();
    store.update("browse", { selection: { keys: allKeys, bytes: 30, t0: 120, t1: 180 } });
    const { links, els, urls } = linksFor(store, allKeys);

    links.viewSelected();
    links.viewCpuProfile();
    links.viewTokioStats();
    links.viewSpanExplorer();

    expect(urls()).toHaveLength(4);
    for (const url of urls()) {
      expect(url.searchParams.getAll("host")).toEqual([]);
      expect(url.searchParams.getAll("s_host")).toEqual([]);
      expect(url.searchParams.get("service") ?? url.searchParams.get("s_svc")).toBe("api");
    }
    // Diff capture builds its side from the same scope.
    const diffSide = selectionScope(store, els);
    expect(diffSide?.get("service")).toBe("api");
    expect(diffSide?.getAll("host")).toEqual([]);
  });

  it("keeps the host of a box over one row", () => {
    const store = loadedStore();
    store.update("browse", { selection: { keys: [allKeys[0]!], bytes: 10, t0: 110, t1: 120 } });
    const { links, els, urls } = linksFor(store);

    links.viewCpuProfile();

    expect(urls()[0]!.searchParams.getAll("host")).toEqual(["host-a"]);
    expect(selectionScope(store, els)?.getAll("host")).toEqual(["host-a"]);
  });

  it("keeps every host when the listing was truncated", () => {
    const store = loadedStore();
    store.update("browse", { listingTruncated: true });
    const { links, urls } = linksFor(store);

    links.viewCpuProfile();

    expect(urls()[0]!.searchParams.getAll("host")).toEqual(["host-a", "host-b"]);
  });

  it("keeps every host selected in the Raw tab", () => {
    const store = loadedStore();
    store.update("ui", { tab: "raw" });
    const { links, urls } = linksFor(store, allKeys);

    links.viewSelected();

    expect(urls()[0]!.searchParams.getAll("s_host")).toEqual(["host-a", "host-b"]);
  });
});
