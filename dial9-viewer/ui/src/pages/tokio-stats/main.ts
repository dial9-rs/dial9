// The Tokio Stats page entry. Entirely an aggregated server-driven surface (no
// trace bytes decoded): /api/tokio-stats is a Server-Sent Events stream that
// pushes a fresh full snapshot as each source file folds and closes at the cap.
// The server owns the refine/stop loop; the page just renders each snapshot.

import {
  Dial9Creds,
  Dial9Session,
  applyToCreds,
  diffServiceLabel,
  nextMaxFiles,
  openSse,
  pageTitle,
  sourceScopeFromStored,
  tokioStatsUrl,
} from "../../lib/trace/index.js";
import type { TokioStatsQuery, TokioStatsResponse } from "../../lib/trace/index.js";
import { mountBrowserLink, mountCopySessionId } from "../../lib/url/index.js";
import { pageEls } from "./dom.js";
import { formatDuration, datetimeToNs, thresholdNs, zoneName } from "./format.js";
import { computeStats, buildDiffModel } from "./stats.js";
import {
  renderPeriods,
  renderTabs,
  renderSinglePeriod,
  renderNotLoaded,
  renderDiff,
  type RowLimits,
  type Tab,
  type WorkerActivityState,
} from "./render.js";
import type { WorkerSortKey } from "./stats.js";
import {
  readScope,
  scopeFromParams,
  parseInitialPeriods,
  buildSyncQuery,
  shouldAutoLoad,
  type ScopeParams,
} from "./url.js";
import { mountTokioStatsKeys } from "./keys.js";
import { parseDiff } from "../../lib/canvas/index.js";

/** One comparison period (module-scoped state). */
interface Period {
  id: number;
  startNs: string | null;
  endNs: string | null;
  data: TokioStatsResponse | null;
  /** In diff mode each side carries its own scope; else undefined (page scope). */
  scope?: ScopeParams;
}

// URL params are read ONCE: the scope is fixed for the page's lifetime, and
// auto-load checks the ORIGINAL query before syncUrl rewrites it.
const originalParams = new URLSearchParams(window.location.search);
// Diff mode: two reconstructed sides, each with its own independent scope.
const diffParsed = parseDiff(originalParams);
const fallbackSource = sourceScopeFromStored("", Dial9Creds.get());
const scope = readScope(diffParsed?.a ?? originalParams, fallbackSource);
const diffMode = diffParsed !== null;

document.title = pageTitle(
  "Tokio Stats",
  diffParsed
    ? diffServiceLabel(diffParsed.a.get("service"), diffParsed.b.get("service"))
    : scope.service,
);

// Restore the link's reader-role (and region) into the creds store so this tab
// has an identity to read the bucket with. The role then rides as a HEADER on
// every /api/tokio-stats request; the request query below carries aws_region
// but NOT aws_role_arn (a role on both header and query is the server's
// ConflictingCredentials 400). In diff mode each side carries its own scope in
// the b64 payload, but the shared identity is the page scope's.
applyToCreds(scope.source, Dial9Creds);

/** The scope a period streams against: its own (diff side) or the page scope. */
function effectiveScope(period: Period): ScopeParams {
  return period.scope ?? scope;
}

const els = pageEls();
mountBrowserLink(els.header, originalParams.toString());
// This tab's session ID for problem reports (#832).
mountCopySessionId(els.header, { pushRight: true });

let periods: Period[] = [];
let periodIdCounter = 0;
let activeTab = "diff"; // "diff" or "p0", "p1", ...

// The `max_files` fold ceiling, raised by "Load more". null lets the server pick
// its own cap; a fresh Load resets it. Applies to every period's stream.
let maxFiles: number | null = null;

/** Highest files_folded across loaded periods, for the next "Load more" ceiling. */
function maxFolded(): number {
  return Math.max(0, ...periods.map((p) => p.data?.coverage?.files_folded ?? 0));
}

/** "Load more" is offered only while idle and some period can still fold more. */
function refreshMoreBtn(): void {
  els.btnMore.disabled = periods.every((p) => {
    const c = p.data?.coverage;
    return c == null || c.files_folded >= c.files_matched;
  });
}

// ── Period management ──

// Timezone mode for the period pickers
let utc = true;

function renderPeriodsNow(): void {
  renderPeriods(els.periods, periods, utc, {
    onUpdate: updatePeriod,
    onRemove: removePeriod,
  });
}

function syncUrl(): void {
  // Diff mode keeps the as-opened versioned link (each side's independent
  // scope cannot be expressed by buildSyncQuery); the
  // p{i}_ period sync is for the normal same-scope multi-period case.
  if (diffMode) return;
  // Keep the pathname explicit so URL updates preserve the current page route.
  history.replaceState(null, "", window.location.pathname + "?" + buildSyncQuery(scope, periods));
}

function addPeriod(startNs: string | null, endNs: string | null): void {
  periods.push({
    id: periodIdCounter++,
    startNs: startNs || null,
    endNs: endNs || null,
    data: null,
  });
  renderPeriodsNow();
  syncUrl();
}

function removePeriod(id: number): void {
  periods = periods.filter((p) => p.id !== id);
  renderPeriodsNow();
  syncUrl();
  renderFromCache();
}

function updatePeriod(id: number, field: "start" | "end", val: string): void {
  const p = periods.find((x) => x.id === id);
  if (p) {
    const ns = datetimeToNs(val, utc);
    if (field === "start") p.startNs = ns;
    else p.endNs = ns;
  }
  syncUrl();
}

// ── Threshold ──

function updateThreshLabel(): void {
  els.threshLabel.textContent = formatDuration(thresholdNs(els.slider.value));
}

// ── Exemplar deep links ──

function openExemplar(url: string): void {
  window.open(url, "_blank");
}

// ── Render pipeline ──

function renderTabsNow(stats: (ReturnType<typeof computeStats>)[]): void {
  const loaded = stats.filter((s) => s).length;
  if (loaded <= 1) {
    els.viewTabs.style.display = "none";
    return;
  }
  els.viewTabs.style.display = "";
  const tabs: Tab[] = [{ id: "diff", label: "⚡ Diff" }];
  periods.forEach((p, i) => {
    if (stats[i]) tabs.push({ id: `p${i}`, label: `P${i + 1} Detail` });
  });
  renderTabs(els.viewTabs, tabs, activeTab, setTab);
}

function setTab(tab: string): void {
  activeTab = tab;
  renderFromCache();
}

// Each rollup table owns its own row cap, changed via a selector in the table
// header. Re-rendering after a change keeps the two independent.
let longPollsLimit = 10;
let schedulingDelaysLimit = 10;

/** The per-table limits + change handlers handed to renderSinglePeriod. */
function rowLimits(): RowLimits {
  return {
    longPolls: longPollsLimit,
    onLongPollsChange: (n: number) => {
      longPollsLimit = n;
      renderFromCache();
    },
    schedulingDelays: schedulingDelaysLimit,
    onSchedulingDelaysChange: (n: number) => {
      schedulingDelaysLimit = n;
      renderFromCache();
    },
  };
}

// "Worker activity" sort + expansion state. Host rows sort by pooled busyness
// descending until the user picks another column.
let workerSortKey: WorkerSortKey = "busyPct";
let workerSortDesc = true;
const expandedHosts = new Set<string>();

/** The worker-activity state + handlers handed to renderSinglePeriod. */
function workerActivity(): WorkerActivityState {
  return {
    sortKey: workerSortKey,
    sortDesc: workerSortDesc,
    expandedHosts,
    onSort: (key: WorkerSortKey) => {
      // Re-clicking the active column flips direction; a new column starts
      // descending (largest first is the useful default for every metric here).
      if (workerSortKey === key) {
        workerSortDesc = !workerSortDesc;
      } else {
        workerSortKey = key;
        workerSortDesc = true;
      }
      renderFromCache();
    },
    onToggleHost: (host: string) => {
      if (expandedHosts.has(host)) expandedHosts.delete(host);
      else expandedHosts.add(host);
      renderFromCache();
    },
  };
}

function renderFromCache(): void {
  const threshNs = thresholdNs(els.slider.value);
  const limits = rowLimits();
  const workers = workerActivity();
  const stats = periods.map((p) => computeStats(p.data, threshNs));
  if (stats.every((s) => !s)) return;

  els.summary.style.display = "";
  renderTabsNow(stats);

  const multi = periods.length > 1 && stats.filter((s) => s).length > 1;

  // A specific period's detail tab -> single-period view.
  if (multi && activeTab.startsWith("p")) {
    const idx = parseInt(activeTab.slice(1), 10);
    const s = stats[idx];
    const period = periods[idx];
    const data = period?.data;
    if (!s || !period || !data) {
      renderNotLoaded(els.tableContainer);
      return;
    }
    renderSinglePeriod(
      els.summary,
      els.tableContainer,
      s,
      data,
      threshNs,
      effectiveScope(period).source,
      openExemplar,
      limits,
      workers,
    );
    return;
  }

  if (!multi) {
    const s = stats.find((x) => x);
    const withData = periods.find((p) => p.data);
    if (!s || !withData || !withData.data) return;
    renderSinglePeriod(
      els.summary,
      els.tableContainer,
      s,
      withData.data,
      threshNs,
      effectiveScope(withData).source,
      openExemplar,
      limits,
      workers,
    );
    return;
  }

  // Diff view.
  const model = buildDiffModel(stats, periods.length);
  renderDiff(els.summary, els.tableContainer, model, periods.length);
}

// ── Data loading (SSE stream) ──

async function loadPeriod(period: Period): Promise<void> {
  // Build the scope query, setting each param only when present / truthy.
  // Omitted keys keep the server's serde defaults; explicit `undefined` is
  // rejected under exactOptionalPropertyTypes. No `refine` flag: the stream
  // owns the fold loop.
  const es = effectiveScope(period);
  const query: TokioStatsQuery = { host: es.host };
  if (es.source.bucket) query.bucket = es.source.bucket;
  // Region on the request URL is required for ambient cross-region reads. Role
  // and literal credentials remain header-only.
  if (es.source.region) query.aws_region = es.source.region;
  if (es.prefix) query.prefix = es.prefix;
  if (es.service) query.service = es.service;
  if (period.startNs) query.start_ns = period.startNs;
  if (period.endNs) query.end_ns = period.endNs;
  if (maxFiles != null) query.max_files = maxFiles;

  // openSse settles when the stream ends; a fetch/HTTP failure (e.g. 404 when
  // no source files match this scope) arrives via onError, captured here so
  // loadAll's catch paints the status line red.
  let streamErr: Error | null = null;
  await openSse(tokioStatsUrl(query), {
    headers: Dial9Session.headers(Dial9Creds.headers()),
    onEvent: (obj) => {
      period.data = obj as TokioStatsResponse;
      renderFromCache();
    },
    onError: (err) => {
      streamErr = err;
    },
  });
  if (streamErr) throw streamErr;
}

async function loadAll(): Promise<void> {
  els.status.textContent = "Loading…";
  els.status.className = "status";
  els.btnMore.disabled = true;
  try {
    // All periods stream concurrently, each closing at the server's cap.
    await Promise.all(periods.map((p) => loadPeriod(p)));
    els.status.textContent = "Complete";
  } catch (e) {
    els.status.textContent =
      "Error: " + (e instanceof Error ? e.message : String(e));
    els.status.className = "status error";
  } finally {
    refreshMoreBtn();
  }
}

// ── Wiring ──

els.tzBtn.addEventListener("click", () => {
  utc = !utc;
  els.tzBtn.textContent = `TZ: ${zoneName(utc)}`;
  renderPeriodsNow();
});
els.btnLoad.addEventListener("click", () => {
  maxFiles = null; // a fresh load starts from the server's default cap
  void loadAll();
});
els.btnMore.addEventListener("click", () => {
  // Raise the fold ceiling to ~4x what's folded so far and re-stream; the
  // server serves the already-folded files instantly, then folds up to the cap.
  maxFiles = nextMaxFiles(maxFolded());
  void loadAll();
});
els.btnAdd.addEventListener("click", () => {
  const last = periods[periods.length - 1];
  if (last && last.startNs && last.endNs) {
    // "Compare against the previous window": the immediately-preceding window
    // of the same span.
    const span = Number(last.endNs) - Number(last.startNs);
    addPeriod(String(Number(last.startNs) - span), last.startNs);
  } else {
    addPeriod(null, null);
  }
});
els.slider.addEventListener("input", () => {
  updateThreshLabel();
  renderFromCache();
});
updateThreshLabel();

// ── Init: restore periods from the URL, render, sync once ──

if (diffParsed) {
  for (const side of [diffParsed.a, diffParsed.b]) {
    periods.push({
      id: periodIdCounter++,
      startNs: side.get("start_ns") || null,
      endNs: side.get("end_ns") || null,
      data: null,
      scope: scopeFromParams(side),
    });
  }
} else {
  for (const b of parseInitialPeriods(originalParams)) {
    periods.push({
      id: periodIdCounter++,
      startNs: b.startNs,
      endNs: b.endNs,
      data: null,
    });
  }
}
renderPeriodsNow();
syncUrl();

// Unified keys: `?` help overlay (the page had no keyboard).
mountTokioStatsKeys();

// Auto-load on open when the original URL carried start_ns or bucket.
if (shouldAutoLoad(originalParams)) void loadAll();
