import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createActions, ROW_H } from "./actions.js";
import { Dial9Creds } from "../../lib/trace/creds.js";
import type { BrowserEls } from "./dom.js";
import { createBrowserStore, type HeatmapSegment } from "./state.js";
import { toRows } from "./segments.js";

function input(value = ""): HTMLInputElement {
  return { value } as HTMLInputElement;
}

function browserEls(service: string): BrowserEls {
  return {
    bucketInput: input("traces-bucket"),
    prefixInput: input("dial9-traces"),
    serviceInput: input(service),
    rangeFrom: input("2026-04-09T19:08"),
    rangeTo: input("2026-04-09T20:08"),
    rawSearchInput: input(),
  } as BrowserEls;
}

function browseResponse(): Response {
  return new Response(JSON.stringify({ objects: [{ key: "opaque", size: 1 }] }), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function stubUrlEnv(): ReturnType<typeof vi.fn> {
  const replaceState = vi.fn();
  vi.stubGlobal("history", { replaceState, pushState: vi.fn() });
  vi.stubGlobal("window", {
    location: { pathname: "/browser.html" },
    Dial9Creds: undefined,
    Dial9UrlState: {
      serialize: (state: Record<string, unknown>) =>
        new URLSearchParams(
          Object.entries(state)
            .filter(([, value]) => value != null && value !== "")
            .map(([key, value]) => [key, String(value)]),
        ).toString(),
    },
  });
  return replaceState;
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("prefix discovery", () => {
  it.each([
    { prefixes: ["version=1/"] },
    { prefixes: ["version=1/", "diagnostics/"] },
  ])(
    "keeps the prefix empty for a versioned layout at the bucket root",
    async ({ prefixes }) => {
      vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
      vi.stubGlobal("window", {
        location: { pathname: "/browser.html" },
        Dial9Creds: undefined,
        Dial9UrlState: { serialize: () => "" },
      });
      vi.stubGlobal(
        "fetch",
        vi.fn(async () =>
          new Response(JSON.stringify(prefixes), {
            status: 200,
            headers: { "content-type": "application/json" },
          }),
        ),
      );

      const store = createBrowserStore();
      const els = browserEls("");
      els.prefixInput.value = "";
      const actions = createActions(store, els);

      await actions.discoverPrefixes();

      expect(els.prefixInput.value).toBe("");
      expect(store.getState().search.suggestions).toEqual([]);
      expect(store.getState().search.prefixPlaceholder).toBe(
        "(no prefix — layout at root)",
      );
    },
  );
});

describe("prefix scope", () => {
  const ROLE_ARN = "arn:aws:iam::123456789012:role/trace-reader";

  function jsonResponse(body: unknown): Response {
    return new Response(JSON.stringify(body), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }

  function setup(service = "") {
    stubUrlEnv();
    vi.stubGlobal("alert", vi.fn());
    const fetchMock = vi.fn(async (url: string) =>
      url.startsWith("/api/credentials/check")
        ? jsonResponse({ ok: true, region: "us-west-2", error: null })
        : url.startsWith("/api/prefixes")
          ? jsonResponse(["dial9-traces/", "other/"])
          : jsonResponse({ objects: [] }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const store = createBrowserStore();
    const els = browserEls(service);
    Object.assign(els, { credsRegion: input() });
    const actions = createActions(store, els);
    const urls = () => fetchMock.mock.calls.map(([url]) => url);
    return { store, els, actions, urls };
  }

  it.each([
    { name: "a visible prefix", server: false },
    { name: "a server prefix", server: true },
  ])("skips root prefix discovery for $name", async ({ server }) => {
    const { store, els, actions, urls } = setup();
    store.update("config", { serverHasPrefix: server });

    await actions.discoverPrefixes();

    expect(urls()).toEqual([]);
    expect(els.prefixInput.value).toBe("dial9-traces");
  });

  it.each([
    { name: "the visible prefix", prefix: "dial9-traces", server: false, sent: "dial9-traces" },
    // The check applies the server default itself, as browse does.
    { name: "the server prefix", prefix: "dial9-traces", server: true, sent: null },
    { name: "the bucket", prefix: "", server: false, sent: null },
  ])("checks and reads at $name", async ({ prefix, server, sent }) => {
    const { store, els, actions, urls } = setup("checkout-api");
    Object.assign(window, { dispatchEvent: vi.fn() });
    Dial9Creds.setRoleArn(ROLE_ARN);
    try {
      store.update("source", {
        ...store.getState().source,
        credentials: { kind: "role", roleArn: ROLE_ARN },
      });
      store.update("config", { serverHasPrefix: server });
      els.prefixInput.value = prefix;

      await actions.detectRegionForBucket("traces-bucket");
      await actions.doTimeRangeSearch();

      const requests = urls().map((url) => new URL(url, "http://x"));
      expect(requests.map((url) => url.pathname)).toEqual([
        "/api/credentials/check",
        "/api/browse",
        "/api/browse",
      ]);
      for (const url of requests) {
        expect(url.searchParams.get("bucket")).toBe("traces-bucket");
        expect(url.searchParams.get("prefix") || null).toBe(sent);
      }
      expect(store.getState().source.region).toBe("us-west-2");
    } finally {
      Dial9Creds.setAmbient();
    }
  });

  it("starts a new bucket from its root", async () => {
    const { store, els, actions, urls } = setup();
    els.prefixInput.value = "";
    await actions.discoverPrefixes();
    expect(els.prefixInput.value).toBe("dial9-traces");

    actions.resetPrefixForBucketChange("traces-bucket", "other-bucket");
    expect(els.prefixInput.value).toBe("");
    expect(store.getState().search.suggestions).toEqual([]);
    els.bucketInput.value = "other-bucket";
    await actions.discoverPrefixes();

    expect(urls()).toEqual([
      "/api/prefixes?bucket=traces-bucket",
      "/api/prefixes?bucket=other-bucket",
    ]);
  });

  it.each([
    { name: "a prefix entered before any bucket", previous: "" },
    { name: "the same bucket", previous: "traces-bucket" },
  ])("keeps $name", ({ previous }) => {
    const { els, actions } = setup();

    actions.resetPrefixForBucketChange(previous, "traces-bucket");

    expect(els.prefixInput.value).toBe("dial9-traces");
  });

  it.each([
    {
      name: "omits an implicit server-default bucket but keeps a typed, URL or chip-selected prefix",
      fromServerDefault: true,
      prefixAutoSelected: false,
      bucket: null,
      prefix: "dial9-traces",
    },
    {
      name: "omits an implicit server-default bucket and its auto-selected prefix",
      fromServerDefault: true,
      prefixAutoSelected: true,
      bucket: null,
      prefix: null,
    },
    {
      name: "serializes an explicit bucket and its auto-selected prefix",
      fromServerDefault: false,
      prefixAutoSelected: true,
      bucket: "traces-bucket",
      prefix: "dial9-traces",
    },
  ])(
    "$name from the URL",
    ({ fromServerDefault, prefixAutoSelected, bucket, prefix }) => {
      const replaceState = stubUrlEnv();
      const store = createBrowserStore();
      const els = browserEls("");
      Object.assign(els, { credsRegion: input() });
      store.update("form", {
        bucketFromServerDefault: fromServerDefault,
        prefixAutoSelected,
      });
      const actions = createActions(store, els);

      actions.syncUrl();

      const url = String(replaceState.mock.calls.at(-1)?.[2]);
      const params = new URL(url, "http://x").searchParams;
      expect(params.get("bucket")).toBe(bucket);
      expect(params.get("prefix")).toBe(prefix);
      // The page keeps browsing the source even when it stays out of the URL.
      expect(store.getState().source.bucket).toBe("traces-bucket");
      expect(els.prefixInput.value).toBe("dial9-traces");
    },
  );

  it.each([
    { name: "clears an auto-selected prefix", selection: "auto", expected: "" },
    // A chip click mirrors the prefix as an explicit selection.
    { name: "keeps a chip-selected prefix", selection: "chip", expected: "dial9-traces" },
    { name: "keeps a typed prefix", selection: "typed", expected: "dial9-traces" },
  ] as const)("$name when its bucket is dropped", async ({ selection, expected }) => {
    const { store, els, actions } = setup();
    if (selection === "typed") {
      actions.mirrorPrefix();
      store.update("search", { suggestions: ["dial9-traces"] });
    } else {
      els.prefixInput.value = "";
      await actions.discoverPrefixes();
      expect(els.prefixInput.value).toBe("dial9-traces");
      expect(store.getState().form.prefixAutoSelected).toBe(true);
      if (selection === "chip") actions.mirrorPrefix();
    }

    actions.dropAutoSelectedPrefix();

    expect(els.prefixInput.value).toBe(expected);
    expect(store.getState().form.prefix).toBe(expected);
    expect(store.getState().form.prefixAutoSelected).toBe(false);
    expect(store.getState().search.suggestions).toEqual([]);
  });

  it("lists empty-result sample keys under the search prefix", async () => {
    const { actions, urls } = setup("checkout-api");

    await actions.doTimeRangeSearch();

    expect(urls()).toHaveLength(2);
    for (const url of urls()) {
      expect(new URL(url, "http://x").searchParams.get("prefix")).toBe("dial9-traces");
    }
  });

  it("lists raw empty-result sample keys under the search prefix", async () => {
    const { els, actions, urls } = setup();
    els.rawSearchInput.value = "dial9-traces/version=1/";

    await actions.doRawSearch();

    expect(urls()).toHaveLength(2);
    expect(new URL(urls()[1]!, "http://x").searchParams.get("prefix")).toBe("dial9-traces");
  });
});

describe("URL service loading", () => {
  it("echoes the discovered layout hint and updates host count after browsing", async () => {
    vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: { serialize: () => "" },
    });
    vi.stubGlobal("alert", vi.fn());

    const key =
      "traces/version=1/date=2026-04-09/service=checkout-api/time=1930/" +
      "instance=host%2Fone/boot=boot/1775763000-0.bin.gz";
    let objects = [{ key, size: 1 }];
    const fetchMock = vi.fn(async (url: string) =>
      url.includes("/api/services")
        ? new Response(
            JSON.stringify({
              services: ["checkout-api"],
              service_metadata: [
                { service: "checkout-api", layout_hint: "opaque/hint" },
              ],
            }),
            { status: 200, headers: { "content-type": "application/json" } },
          )
        : new Response(JSON.stringify({ objects }), {
            status: 200,
            headers: { "content-type": "application/json" },
          }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const store = createBrowserStore();
    const actions = createActions(store, browserEls(""));
    await actions.discoverServices();

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock.mock.calls[1]![0]).toContain("service=checkout-api");
    expect(fetchMock.mock.calls[1]![0]).toContain("layout_hint=opaque%2Fhint");
    expect(store.getState().browse.serviceMetadata).toEqual([
      {
        service: "checkout-api",
        layout_hint: "opaque/hint",
        host_count: 1,
      },
    ]);

    objects = [];
    await actions.doTimeRangeSearch();
    expect(store.getState().browse.serviceMetadata).toEqual([
      {
        service: "checkout-api",
        layout_hint: "opaque/hint",
        host_count: 0,
      },
    ]);
  });

  it("records a truncated browse listing", async () => {
    vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: { serialize: () => "" },
    });
    vi.stubGlobal("alert", vi.fn());
    const body = JSON.stringify({ objects: [{ key: "opaque", size: 1 }], truncated: true });
    vi.stubGlobal("fetch", vi.fn(async () => new Response(body, { status: 200 })));

    const store = createBrowserStore();
    await createActions(store, browserEls("checkout-api")).discoverServices();

    expect(store.getState().browse.listingTruncated).toBe(true);
  });

  it("skips discovery, preserves the service, and reloads an unlisted history service", async () => {
    const replaceState = vi.fn();
    vi.stubGlobal("history", { replaceState, pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: {
        serialize: (state: { service?: string }) =>
          state.service ? `service=${encodeURIComponent(state.service)}` : "",
      },
    });
    // Typed arg so mock.calls[n][0] (the request URL) is indexable (TS2493).
    const fetchMock = vi.fn(async (_url: string) => browseResponse());
    vi.stubGlobal("fetch", fetchMock);
    vi.stubGlobal("alert", vi.fn());

    const store = createBrowserStore();
    const els = browserEls("checkout-api");
    const actions = createActions(store, els);

    await actions.discoverServices();

    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0]![0]).toContain("/api/browse?");
    expect(fetchMock.mock.calls[0]![0]).toContain("service=checkout-api");
    expect(fetchMock.mock.calls[0]![0]).not.toContain("/api/services");
    expect(store.getState().browse.activeService).toBe("checkout-api");
    expect(replaceState).toHaveBeenLastCalledWith(
      null,
      "",
      "/browser.html?service=checkout-api",
    );

    actions.selectService("worker", "replace");
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));

    expect(fetchMock.mock.calls[1]![0]).toContain("service=worker");
    expect(store.getState().browse.services).toEqual(["worker"]);
    expect(store.getState().browse.activeService).toBe("worker");
    expect(replaceState).toHaveBeenLastCalledWith(
      null,
      "",
      "/browser.html?service=worker",
    );
  });

  it("ignores a stale discovery response after history selects a service", async () => {
    const replaceState = vi.fn();
    vi.stubGlobal("history", { replaceState, pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: {
        serialize: (state: { service?: string }) =>
          state.service ? `service=${encodeURIComponent(state.service)}` : "",
      },
    });
    vi.stubGlobal("alert", vi.fn());

    let resolveDiscovery!: (response: Response) => void;
    const delayedDiscovery = new Promise<Response>((resolve) => {
      resolveDiscovery = resolve;
    });
    const fetchMock = vi.fn((url: string) =>
      url.includes("/api/services")
        ? delayedDiscovery
        : Promise.resolve(browseResponse()),
    );
    vi.stubGlobal("fetch", fetchMock);

    const store = createBrowserStore();
    const els = browserEls("");
    const actions = createActions(store, els);
    const discovery = actions.discoverServices();
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

    actions.selectService("worker", "replace");
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    resolveDiscovery(
      new Response(JSON.stringify({ services: ["api"] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
    );
    await discovery;

    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(store.getState().browse.services).toEqual(["worker"]);
    expect(store.getState().browse.activeService).toBe("worker");
    expect(els.serviceInput.value).toBe("worker");
    expect(replaceState).toHaveBeenLastCalledWith(
      null,
      "",
      "/browser.html?service=worker",
    );
  });
});

describe("submitBrowseSearch validation", () => {
  function stubEnv() {
    vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: { serialize: () => "" },
    });
    const fetchMock = vi.fn(async () => browseResponse());
    vi.stubGlobal("fetch", fetchMock);
    return fetchMock;
  }

  it("alerts and does not fetch when the bucket is empty", () => {
    const fetchMock = stubEnv();
    const alertMock = vi.fn();
    vi.stubGlobal("alert", alertMock);

    const els = browserEls("");
    els.bucketInput.value = "";
    const actions = createActions(createBrowserStore(), els);

    actions.submitBrowseSearch();

    expect(alertMock).toHaveBeenCalledWith("Bucket is required");
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("alerts and does not fetch when the time range is unparseable", () => {
    const fetchMock = stubEnv();
    const alertMock = vi.fn();
    vi.stubGlobal("alert", alertMock);

    const els = browserEls("");
    els.rangeFrom.value = "";
    const actions = createActions(createBrowserStore(), els);

    actions.submitBrowseSearch();

    expect(alertMock).toHaveBeenCalledWith("Select a time range");
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("runs discovery when the bucket and range are valid", async () => {
    const fetchMock = stubEnv();
    const alertMock = vi.fn();
    vi.stubGlobal("alert", alertMock);

    const els = browserEls("checkout-api");
    const actions = createActions(createBrowserStore(), els);

    actions.submitBrowseSearch();
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

    expect(alertMock).not.toHaveBeenCalled();
  });
});

describe("clearBrowseNoService", () => {
  it("invalidates an in-flight browse so a late response cannot repopulate the cleared pane", async () => {
    vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: { serialize: () => "" },
    });
    vi.stubGlobal("alert", vi.fn());

    let resolveBrowse!: (response: Response) => void;
    const delayedBrowse = new Promise<Response>((resolve) => {
      resolveBrowse = resolve;
    });
    const fetchMock = vi.fn(() => delayedBrowse);
    vi.stubGlobal("fetch", fetchMock);

    const store = createBrowserStore();
    const els = browserEls("checkout-api");
    const actions = createActions(store, els);

    // A browse search is in flight for the previously-selected service.
    const search = actions.doTimeRangeSearch();
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

    // Back-navigation to a no-service entry clears the pane.
    actions.clearBrowseNoService();
    expect(store.getState().browse.activeService).toBeNull();
    expect(els.serviceInput.value).toBe("");

    // The stale response resolves; the generation guard must drop it so the
    // cleared no-service pane survives.
    resolveBrowse(browseResponse());
    await search;

    expect(store.getState().browse.activeService).toBeNull();
    expect(store.getState().browse.rows).toEqual([]);
    expect(store.getState().browse.status.text).toBe(
      "Choose a service to browse its traces.",
    );
  });
});

describe("single-host focus", () => {
  beforeEach(() => {
    stubUrlEnv();
  });

  function setup() {
    const segments: HeatmapSegment[] = [
      ["api", "host-1"],
      ["api", "host-10"],
      ["worker", "host-1"],
    ].map(([service, host]) => ({
      key: `traces/2026-04-09/1910/${service}/${host}/boot/1000-0.bin.gz`,
      size: 10,
      start: 100,
      end: 200,
      layout: "known",
      service: service!,
      host: host!,
      bootId: "boot",
    }));
    const rows = toRows(segments);
    const store = createBrowserStore();
    store.update("browse", {
      services: ["api", "worker"],
      activeService: "api",
      segments,
      rows,
      domain: { tMin: 110, tMax: 190 },
      fullDomain: { tMin: 100, tMax: 200 },
      heatmapVisible: true,
    });
    const els = browserEls("api");
    Object.assign(els, { heatmapCanvas: { clientWidth: 100, style: {} } });
    return { store, rows, els, actions: createActions(store, els) };
  }

  it("focuses the exact service/host, clears hidden selections, and selects only the visible row", () => {
    const { store, rows, actions } = setup();
    const target = rows.find((row) => row.service === "worker")!;
    const { domain, fullDomain } = store.getState().browse;
    actions.finalizeSelection(0, 100, 0, rows.length * ROW_H);
    expect(actions.getSelectedKeys()).toHaveLength(3);

    actions.focusHost(target);

    expect(store.getState().browse.rows).toEqual([target]);
    expect(store.getState().browse.unfocusedRows).toBe(rows);
    expect(store.getState().browse.domain).toBe(domain);
    expect(store.getState().browse.fullDomain).toBe(fullDomain);
    expect(actions.getSelectedKeys()).toEqual([]);
    actions.selectSegmentAt(50, ROW_H / 2);
    expect(actions.getSelectedKeys()).toEqual(target.segments.map((segment) => segment.key));
    expect(store.getState().browse.selection!.rows).toEqual([0, 0]);
    actions.finalizeSelection(0, 100, 0, rows.length * ROW_H);
    expect(actions.getSelectedKeys()).toEqual(target.segments.map((segment) => segment.key));
  });

  it("restores original row order and data without changing the time window or retaining stale selection", () => {
    const { store, rows, actions } = setup();
    const domain = store.getState().browse.domain;
    actions.focusHost(rows[1]!);
    actions.focusHost(rows[1]!);
    actions.selectSegmentAt(50, 0);
    actions.showAllHosts();

    expect(store.getState().browse.rows).toBe(rows);
    expect(store.getState().browse.domain).toBe(domain);
    expect(store.getState().browse.unfocusedRows).toBeNull();
    expect(actions.getSelectedKeys()).toEqual([]);
    actions.showAllHosts();
    expect(store.getState().browse.rows).toBe(rows);
  });

  it("keeps focus through zoom and reset, and retains the zoom when all hosts return", () => {
    const { store, rows, actions } = setup();
    actions.focusHost(rows[1]!);
    actions.zoomToX(20, 80);
    const zoomed = store.getState().browse.domain;
    expect(zoomed).toEqual({ tMin: 126, tMax: 174 });
    actions.showAllHosts();
    expect(store.getState().browse.domain).toBe(zoomed);
    actions.focusHost(rows[1]!);
    actions.resetHeatmapZoom();
    expect(store.getState().browse.rows).toEqual([rows[1]]);
    expect(store.getState().browse.domain).toEqual({ tMin: 100, tMax: 200 });
  });

  it.each(["resetBrowsePane", "clearBrowseNoService"] as const)(
    "%s discards focus so old hosts cannot be restored",
    (reset) => {
      vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
      vi.stubGlobal("window", {
        location: { pathname: "/browser.html" },
        Dial9UrlState: { serialize: () => "" },
      });
      const { store, rows, actions } = setup();
      actions.focusHost(rows[1]!);
      actions[reset]();
      actions.showAllHosts();
      actions.focusHost(rows[1]!);
      expect(store.getState().browse.rows).toEqual([]);
      expect(store.getState().browse.unfocusedRows).toBeNull();
    },
  );

  it("discards focus on new results and on service changes", async () => {
    vi.stubGlobal("history", { replaceState: vi.fn(), pushState: vi.fn() });
    vi.stubGlobal("window", {
      location: { pathname: "/browser.html" },
      Dial9Creds: undefined,
      Dial9UrlState: { serialize: () => "" },
    });
    vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify({
      objects: [{
        key: "traces/2026-04-09/1910/api/new-host/boot/1775761800-0.bin.gz",
        size: 10,
      }],
    }), { status: 200 })));
    const { store, rows, actions } = setup();
    actions.focusHost(rows[1]!);
    await actions.doTimeRangeSearch();
    const newRows = store.getState().browse.rows;
    expect(newRows).toHaveLength(1);
    expect(newRows[0]!.host).toBe("new-host");
    expect(store.getState().browse.unfocusedRows).toBeNull();
    actions.showAllHosts();
    actions.focusHost(rows[1]!);
    expect(store.getState().browse.rows).toBe(newRows);

    actions.focusHost(newRows[0]!);
    actions.selectService("worker");
    await vi.waitFor(() => expect(store.getState().browse.unfocusedRows).toBeNull());
    expect(store.getState().browse.rows).not.toBe(newRows);
    expect(store.getState().browse.activeService).toBe("worker");
  });
});

describe("heatmap segment selection", () => {
  it("ends at the next segment start instead of its delayed upload time", () => {
    stubUrlEnv();
    const store = createBrowserStore();
    const selected: HeatmapSegment = {
      key: "traces/2026-04-09/1910/shale/h1/100-0.bin.gz",
      size: 1,
      start: 100,
      // The segment rotated at 110, but S3 completed its upload a second later.
      end: 111,
      layout: "known",
      service: "shale",
      host: "h1",
      bootId: "",
    };
    const next: HeatmapSegment = {
      ...selected,
      key: "traces/2026-04-09/1910/shale/h1/110-1.bin.gz",
      start: 110,
      end: 120,
    };
    const segments = [selected, next];
    store.update("browse", {
      segments,
      rows: toRows(segments),
      domain: { tMin: 100, tMax: 120 },
    });
    const els = browserEls("");
    Object.assign(els, { heatmapCanvas: { clientWidth: 100, style: {} } });

    createActions(store, els).selectSegmentAt(0, 0);

    expect(store.getState().browse.selection).toMatchObject({
      keys: [selected.key],
      t0: 100,
      t1: 110,
    });
  });

  it("updates the absolute time range and URL after zooming", () => {
    const replaceState = stubUrlEnv();

    const store = createBrowserStore();
    store.update("search", { quickRange: 1 });
    store.update("browse", {
      domain: { tMin: 1_775_761_800, tMax: 1_775_761_920 },
    });
    const els = browserEls("shale");
    Object.assign(els, { heatmapCanvas: { clientWidth: 120, style: {} } });

    createActions(store, els).zoomToX(15, 105);

    expect(store.getState().search.quickRange).toBeNull();
    expect(els.rangeFrom.value).toBe("2026-04-09T19:10:15");
    expect(els.rangeTo.value).toBe("2026-04-09T19:11:45");
    expect(replaceState).toHaveBeenLastCalledWith(
      null,
      "",
      expect.stringContaining("from=1775761815"),
    );
    expect(replaceState).toHaveBeenLastCalledWith(
      null,
      "",
      expect.stringContaining("to=1775761905"),
    );
  });

  it("freezes a relative browse range around a separately linked drag selection", () => {
    const replaceState = stubUrlEnv();

    const store = createBrowserStore();
    store.update("search", { quickRange: 1 });
    const selected: HeatmapSegment = {
      key: "traces/2026-04-09/1910/shale/h1/1775761800-0.bin.gz",
      size: 1,
      start: 1_775_761_800,
      end: 1_775_761_920,
      layout: "known",
      service: "shale",
      host: "h1",
      bootId: "",
    };
    store.update("browse", {
      segments: [selected],
      rows: toRows([selected]),
      domain: { tMin: 1_775_761_800, tMax: 1_775_761_920 },
    });
    const els = browserEls("shale");
    Object.assign(els, { heatmapCanvas: { clientWidth: 120, style: {} } });

    createActions(store, els).finalizeSelection(15, 105, 0, 26);

    expect(store.getState().browse.selection).toMatchObject({
      t0: 1_775_761_800,
      t1: 1_775_761_920,
      window: [1_775_761_815, 1_775_761_905],
    });
    expect(store.getState().search.quickRange).toBeNull();
    expect(els.rangeFrom.value).toBe("2026-04-09T19:08");
    expect(els.rangeTo.value).toBe("2026-04-09T20:08");

    const url = new URL(
      String(replaceState.mock.calls.at(-1)![2]),
      "http://viewer.example",
    );
    expect(url.searchParams.get("last")).toBeNull();
    expect(url.searchParams.get("from")).toBe("1775761680");
    expect(url.searchParams.get("to")).toBe("1775765280");
    expect(url.searchParams.get("s_from")).toBe("1775761815");
    expect(url.searchParams.get("s_to")).toBe("1775761905");
    expect(url.searchParams.getAll("s_host")).toEqual(["h1"]);
    expect(url.searchParams.get("s_bucket")).toBeNull();
    expect(url.searchParams.get("s_region")).toBeNull();
    expect(url.searchParams.get("s_svc")).toBeNull();
  });

  it("restores a linked drag window after the browse rows load", () => {
    stubUrlEnv();
    const store = createBrowserStore();
    const selected: HeatmapSegment = {
      key: "traces/2026-04-09/1910/shale/h1/1775761800-0.bin.gz",
      size: 1,
      start: 1_775_761_800,
      end: 1_775_761_920,
      layout: "known",
      service: "shale",
      host: "h1",
      bootId: "",
    };
    store.update("browse", {
      segments: [selected],
      rows: toRows([selected]),
      domain: { tMin: 1_775_761_800, tMax: 1_775_761_920 },
    });

    createActions(store, browserEls("shale")).restoreHeatmapSelection({
      bucket: "traces-bucket",
      region: "",
      roleArn: "",
      credentialMode: "ambient",
      prefix: "traces",
      service: "shale",
      hosts: ["h1"],
      from: 1_775_761_815,
      to: 1_775_761_905,
    });

    expect(store.getState().browse.selection).toMatchObject({
      keys: [selected.key],
      t0: 1_775_761_800,
      t1: 1_775_761_920,
      window: [1_775_761_815, 1_775_761_905],
      rows: [0, 0],
    });
  });
});
