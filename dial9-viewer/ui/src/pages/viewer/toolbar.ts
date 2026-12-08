// The viewer toolbar: file info, analysis buttons, time display + range. A
// store-wired controller (createToolbar) rendered into the shell's toolbar
// slots; every handler dispatches store actions (or an injected seam) and never
// renders. Every control has a `title` + accessible name.
//
// The analysis buttons open region-analysis surfaces via injected callbacks, NOT
// `selection.sidebarRange` directly, because setting that range with no sidebar
// to clear it would soft-lock keyboard selection. Set/Clear Range reparse the
// retained buffer via injected callbacks too. Time toggles and goto are fully
// wired here.

import { html, type TemplateResult } from "lit-html";
import { classMap } from "lit-html/directives/class-map.js";
import { keyed } from "lit-html/directives/keyed.js";
import { repeat } from "lit-html/directives/repeat.js";
import type { ViewerStore } from "../../store/store.js";
import type { StoreState, ViewportSlice } from "../../types/state.js";
import type {
  ParsedTrace,
  PointOfInterest,
  PointOfInterestType,
  SegmentIdentity,
} from "../../types/trace.js";
import type { KeyBinding } from "../../lib/interact/keyboard.js";
import { parseGotoTime, type GotoTime } from "../../lib/interact/goto-time.js";
import {
  formatHumanDuration,
  hasCpuProfileSamples,
  readSegmentIdentity,
  readSegmentMetadataEntries,
  reconcileIdentity,
  type IdentityField,
  type ReconciledIdentity,
} from "../../lib/trace/index.js";
import {
  durationLabel,
  kindLabel,
  poiSourceFor,
  poisForFilter,
  POI_WORST_N_DEFAULT,
  redFlagLabel,
  redFlagSummary,
  relTimeLabel,
  workerLabel,
  type PoiSource,
  type RedFlag,
} from "./poi.js";
import {
  isRanked,
  redFlagsOverview,
  severityTier,
  stallAxisPosition,
  STALL_AXIS_TICKS,
  type RankedFlag,
} from "./red-flags.js";
import { traceDisplayBounds } from "./trace-bounds.js";
import { createInfoMenu } from "./info-menu.js";
import { copyValue } from "../../components/copy-value.js";

/** Which whole-trace analysis an analysis button opens. */
export type AnalysisKind = "cpu" | "blocking" | "heap";

/** Injected surface seams for controls whose panels other components own. */
export interface ToolbarDeps {
  /** Open the trace-wide catalogue of graphable custom-event fields. */
  onOpenFieldCharts(): void;
  /** Open a whole-trace analysis in the inspector. */
  onOpenAnalysis(kind: AnalysisKind): void;
  /** List a detector in the issues rail, without moving the view. */
  onShowInRail(type: PointOfInterestType): void;
  /** Show a detector in the issues rail and jump to one of its occurrences. */
  onJumpToOccurrence(type: PointOfInterestType, poi: PointOfInterest): void;
  /** Set a time-range filter from the current viewport (reparse). */
  onSetRange(range: { startNs: number; endNs: number }): void;
  /** Clear the active time-range filter (reparse). */
  onClearRange(): void;
  /**
   * The S3-key-derived svc/host identity from the viewer URL. A boot constant
   * read once from `location.search` by the page entry; the file-info surface
   * reconciles it against the trace-EMBEDDED metadata (embedded wins,
   * disagreeing key-derived value tooltipped). Omitted (or `{}`) when the viewer
   * was not opened from the S3 browser handoff.
   */
  keyDerivedIdentity?: SegmentIdentity;
}

export interface ToolbarController {
  /** File info: filename + structured meta. Fills the file-info slot. */
  fileInfoTemplate(state: StoreState, sourceLabel: string): TemplateResult;
  /** Red-flags summary + analysis buttons + info menu. Fills the Analysis slot. */
  analysisTemplate(state: StoreState, sourceLabel: string): TemplateResult;
  /** Time toggles + goto + Set/Clear Range. Fills the Time slot. */
  timeTemplate(state: StoreState): TemplateResult;
  /** `g` goto-time accelerator - focuses the goto input. */
  keyBindings: readonly KeyBinding[];
  dispose(): void;
}

// ── goto-time math ────────────────────────────────────────────────────────

/**
 * Resolve a parsed goto input to an absolute trace timestamp (ns). Absolute
 * seconds are an offset from the trace start (`minTs`, matching the default
 * relative axis); a `+`/`-` relative offset is measured from the current view
 * CENTER (the "current position" the goto grammar refers to).
 */
export function gotoTargetNs(goto: GotoTime, vp: ViewportSlice): number {
  const offsetNs = goto.seconds * 1e9;
  if (goto.relative) return (vp.viewStart + vp.viewEnd) / 2 + offsetNs;
  return vp.minTs + offsetNs;
}

/**
 * Center the viewport on `target` (ns), PRESERVING the current view duration
 * and clamping to [minTs, maxTs] (so a goto near a bound butts against it and
 * keeps its width, like the arrow pan). Returns the new window.
 */
export function gotoWindow(
  target: number,
  vp: ViewportSlice,
): { viewStart: number; viewEnd: number } {
  const dur = vp.viewEnd - vp.viewStart || 1e6;
  let viewStart = target - dur / 2;
  let viewEnd = viewStart + dur;
  if (viewStart < vp.minTs) {
    viewStart = vp.minTs;
    viewEnd = viewStart + dur;
  }
  if (viewEnd > vp.maxTs) {
    viewEnd = vp.maxTs;
    viewStart = Math.max(vp.minTs, viewEnd - dur);
  }
  return { viewStart, viewEnd };
}

// ── derived toolbar flags (from the resident trace) ─────────────────────

/** Count of tasks spawned without wake tracking (raw `tokio::spawn`). */
export function uninstrumentedCount(trace: ParsedTrace): number {
  let n = 0;
  for (const instrumented of trace.taskInstrumented.values()) {
    if (!instrumented) n += 1;
  }
  return n;
}

// ── controller ───────────────────────────────────────────────────────────

export function createToolbar(
  store: ViewerStore,
  deps: ToolbarDeps,
): ToolbarController {
  const menu = createInfoMenu();
  const flagsMenu = createInfoMenu();
  /** Apply the goto input's value: parse -> move viewport, or ignore junk. */
  function applyGoto(raw: string): void {
    const goto = parseGotoTime(raw);
    if (goto === null) return; // invalid input: the field re-prompts, never guess
    const vp = store.getState().viewport;
    if (vp.maxTs <= vp.minTs) return; // no trace loaded
    const target = gotoTargetNs(goto, vp);
    store.update("viewport", gotoWindow(target, vp));
  }

  function onGotoKey(e: KeyboardEvent): void {
    if (e.key !== "Enter") return;
    const input = e.target as HTMLInputElement;
    applyGoto(input.value);
    input.value = "";
  }

  function toggleTimeMode(): void {
    const mode = store.getState().uiPrefs.timeMode === "rel" ? "abs" : "rel";
    store.update("uiPrefs", { timeMode: mode });
  }
  function toggleTz(): void {
    const tz = store.getState().uiPrefs.tz === "utc" ? "local" : "utc";
    store.update("uiPrefs", { tz });
  }
  function setRange(): void {
    const vp = store.getState().viewport;
    deps.onSetRange({ startNs: vp.viewStart, endNs: vp.viewEnd });
  }

  const keyBindings: readonly KeyBinding[] = [
    {
      // `g`: focus the goto-time input. Declines (falls through) when the input
      // is not on the page (no trace yet).
      key: "g",
      onKey: () => {
        const input = document.querySelector<HTMLInputElement>("[data-goto-input]");
        if (input === null) return false;
        input.focus();
        input.select();
      },
    },
  ];

  const keyDerivedIdentity = deps.keyDerivedIdentity ?? {};

  return {
    fileInfoTemplate: (state, sourceLabel) =>
      fileInfoTemplate(state, sourceLabel, keyDerivedIdentity),
    analysisTemplate: (state, sourceLabel) =>
      analysisTemplate(state, sourceLabel, deps, menu.onToggle, flagsMenu.onToggle),
    timeTemplate: (state) =>
      timeTemplate(state, { toggleTimeMode, toggleTz, onGotoKey, setRange, onClearRange: deps.onClearRange }),
    keyBindings,
    dispose(): void {
      menu.dispose();
      flagsMenu.dispose();
    },
  };
}

// ── file info + identity ──────────────────────────────────────────────────

function fileInfoTemplate(
  state: StoreState,
  sourceLabel: string,
  keyDerived: SegmentIdentity,
): TemplateResult {
  const trace = state.trace.trace;
  const identity = reconcileIdentity(readSegmentIdentity(trace), keyDerived);
  const meta = fileMetaText(trace);
  const chips = (identity.service ? 1 : 0) + (identity.host ? 1 : 0);
  // One group so the toolbar can ellipsize it, rather than wrap, when space
  // runs short; each part tooltips its full text. The chip count sets the
  // group's minimum width (viewer.css).
  return html`<span class="d9-file-info" data-chips=${chips}>
    <span class="d9-file-name" title=${sourceLabel}>${sourceLabel}</span>
    ${identityTemplate(identity)}
    <span class="d9-file-meta" data-file-meta id="toolbar-row-data" title=${meta}
      >${meta}</span
    >
  </span>`;
}

/**
 * The trace-embedded service/host identity chips. Renders nothing when neither
 * the trace metadata nor the URL params yield a value (e.g. an old trace loaded
 * without an S3-key handoff). Each chip shows the embedded metadata value (which
 * wins) and, when the S3-key-derived value disagrees, tooltips that key-derived
 * value.
 */
function identityTemplate(identity: ReconciledIdentity): TemplateResult | string {
  const chips: TemplateResult[] = [];
  if (identity.service) chips.push(identityChip("service", identity.service));
  if (identity.host) chips.push(identityChip("host", identity.host));
  if (chips.length === 0) return "";
  return html`<span class="d9-file-identity" data-file-identity>${chips}</span>`;
}

function identityChip(
  field: "service" | "host",
  info: IdentityField,
): TemplateResult {
  const title =
    info.keyDerived !== undefined
      ? `${field}: ${info.value} (trace metadata; S3 key says "${info.keyDerived}")`
      : `${field}: ${info.value} (from ${info.fromMetadata ? "trace metadata" : "S3 key"})`;
  return html`<span class="d9-file-identity-item" data-identity=${field} title=${title}
    ><span class="d9-file-identity-key">${field}</span
    ><span class="d9-file-identity-value">${info.value}</span></span
  >`;
}

/** The stats line: truncation/filter notes first (they stay visible when the
 *  toolbar shortens the line), then events, workers, duration. */
export function fileMetaText(trace: ParsedTrace | null): string {
  if (trace === null) return "no trace loaded";
  const workers = new Set(trace.tidToWorker.values()).size;
  const parts: string[] = [];
  if (trace.truncated) parts.push("truncated");
  if (trace.timeFiltered) parts.push("range-filtered");
  parts.push(`${trace.events.length.toLocaleString()} events`, `${workers} workers`);
  const bounds = traceDisplayBounds(trace);
  if (bounds !== null) parts.push(formatHumanDuration(bounds.maxTs - bounds.minTs));
  return parts.join(" · ");
}

// ── red-flags summary + analysis buttons + info menu ──────────────────────

function analysisTemplate(
  state: StoreState,
  sourceLabel: string,
  deps: ToolbarDeps,
  onInfoToggle: (event: Event) => void,
  onFlagsToggle: (event: Event) => void,
): TemplateResult {
  const trace = state.trace.trace;
  if (trace === null) {
    return html`<span class="d9-slot-hint">No analysis yet</span>`;
  }
  const source = poiSourceFor(trace);
  const schedCount = source.schedDelays.length;
  const cpuCount = trace.cpuSamples.length;
  const heapCount = trace.allocEvents.length;
  const uninstrumented = uninstrumentedCount(trace);

  return html`
    ${redFlagsMenu(trace, state.poi.spawnThresholdUs, state.viewport.minTs, onFlagsToggle, deps)}
    ${fieldChartsButton(deps.onOpenFieldCharts)}
    ${schedCount > 0
      ? analysisButton(
          "d9-btn-blocking",
          "⚠ Blocking Calls",
          "Show scheduling delays and blocking-call analysis for the whole trace",
          () => deps.onOpenAnalysis("blocking"),
        )
      : ""}
    ${hasCpuProfileSamples(trace.cpuSamples)
      ? analysisButton(
          "d9-btn-flamegraph",
          `🔥 Flamegraph (${cpuCount.toLocaleString()})`,
          "Show a CPU flamegraph for the whole trace",
          () => deps.onOpenAnalysis("cpu"),
        )
      : ""}
    ${heapCount > 0
      ? analysisButton(
          "d9-btn-heap",
          `🔥 Heap (${heapCount.toLocaleString()})`,
          "Show a heap-allocation flamegraph for the whole trace",
          () => deps.onOpenAnalysis("heap"),
        )
      : ""}
    ${infoMenu(trace, sourceLabel, uninstrumented, onInfoToggle)}
  `;
}

function fieldChartsButton(onClick: () => void): TemplateResult {
  const title = "Browse graphable custom-event fields";
  return html`
    <button
      type="button"
      class="d9-toolbar-btn d9-field-charts-btn"
      id="d9-btn-field-charts"
      title=${title}
      aria-label=${title}
      @click=${onClick}
    >
      <svg
        viewBox="0 0 16 16"
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
        aria-hidden="true"
        focusable="false"
      >
        <path d="M2.5 2.5v11h11"></path>
        <path d="m4 10 2.5-3 2.2 1.8L12.5 4"></path>
      </svg>
      Field charts
    </button>
  `;
}

/** Occurrences listed per detector before "More in the issues rail". */
const OCCURRENCES_SHOWN = 5;

/** The red-flags control's visible and accessible name: every detector
 *  finding is gathered behind it. */
const PROBLEM_AREAS = "Problem areas";

/**
 * The red flags, as one control named "Problem areas": the toolbar shows the
 * single worst stall (colored by severity) and how many other detectors fired,
 * under that name. Clicking it opens
 * a floating panel: the ranked detectors worst first on a shared log time axis,
 * then the counted ones, each opening onto its worst occurrences. Each
 * occurrence jumps the viewer to that exact point, as its issues-rail row does.
 */
function redFlagsMenu(
  trace: ParsedTrace,
  spawnThresholdUs: number,
  minTs: number,
  onToggle: (event: Event) => void,
  deps: ToolbarDeps,
): TemplateResult | string {
  const source = poiSourceFor(trace);
  const summary = redFlagSummary(source, spawnThresholdUs);
  if (summary.length === 0) return "";
  const { ranked, counted } = redFlagsOverview(summary);
  const worst = ranked[0];
  const others = summary.length - 1;
  const tier = worst === undefined ? "low" : severityTier(worst.worstNs);
  const headline =
    worst === undefined
      ? redFlagLabel(counted[0]!)
      : `${kindLabel(worst.type)} ${formatHumanDuration(worst.worstNs)}`;
  const label = `${worst === undefined ? "" : "worst "}${headline}`;
  const ariaLabel = `${PROBLEM_AREAS}: ${label}${
    others > 0 ? `, ${others} more detector${others === 1 ? "" : "s"}` : ""
  }`;
  const title = `Worst in this trace: ${summary.map(redFlagLabel).join(", ")}`;
  // Close the panel and hand focus back to its summary (the button it hid
  // would otherwise drop focus to <body>), then act.
  const closeThen = (event: Event, then: () => void): void => {
    const menu = (event.currentTarget as HTMLElement).closest(".d9-redflags-menu");
    if (menu instanceof HTMLDetailsElement) {
      menu.open = false;
      menu.querySelector<HTMLElement>(":scope > summary")?.focus();
    }
    then();
  };
  const ctx: FlagContext = {
    source,
    spawnThresholdUs,
    minTs,
    jump: (type, poi) => (event) =>
      closeThen(event, () => deps.onJumpToOccurrence(type, poi)),
    showInRail: (type) => (event) => closeThen(event, () => deps.onShowInRail(type)),
  };
  // Groups are keyed by detector, so one the user expanded or collapsed keeps
  // that state when the ranking changes; `?open` is re-applied only when a
  // group gains or loses first place. A new trace (New File, Set Range)
  // rebuilds them, so it starts with only its worst detector open.
  const body = html`
    ${ranked.length > 0
      ? html`<div class="d9-redflags-heading">Worst stall by detector</div>
          <div class="d9-redflags-axis" aria-hidden="true">
            ${STALL_AXIS_TICKS.map(
              (t) =>
                html`<span style=${`left: ${stallAxisPosition(t.ns) * 100}%`}>${t.label}</span>`,
            )}
          </div>
          ${repeat(ranked, (f) => f.type, (f, i) => flagGroup(f, i === 0, ctx))}`
      : ""}
    ${counted.length > 0
      ? html`<div class="d9-redflags-heading">Instrumentation</div>
          ${repeat(
            counted,
            (f) => f.type,
            // Only one group starts open: the worst ranked one, else the first.
            (f, i) => flagGroup(f, worst === undefined && i === 0, ctx),
          )}`
      : ""}
  `;
  // The status span announces the summary when it changes (a disclosure
  // button cannot itself be a live region).
  return html`
    <span class="d9-sr-only" role="status">${ariaLabel}</span>
    <details class="d9-redflags-menu" data-redflags data-tier=${tier} @toggle=${onToggle}>
      <summary
        class="d9-redflags-summary"
        data-tier=${tier}
        title=${title}
        aria-label=${ariaLabel}
      >
        <!-- The aria-label is the accessible name; hiding the visible copy
             keeps screen readers from reading it again as a description. -->
        <span class="d9-redflags-name" aria-hidden="true">${PROBLEM_AREAS}</span>
        <span class="d9-redflags-line" aria-hidden="true">
          <span class="d9-redflags-dot"></span>
          <span
            >${worst === undefined ? "" : html`<span class="d9-redflags-label">worst </span>`}<span
              class="d9-redflags-headline"
              >${headline}</span
            ></span
          >
          ${others > 0 ? html`<span class="d9-redflags-more">+${others}</span>` : ""}
        </span>
      </summary>
      <div class="d9-info-menu-body d9-redflags-panel" role="group" aria-label=${PROBLEM_AREAS}>
        ${keyed(trace, body)}
      </div>
    </details>
  `;
}

interface FlagContext {
  source: PoiSource;
  spawnThresholdUs: number;
  minTs: number;
  jump(type: PointOfInterestType, poi: PointOfInterest): (event: Event) => void;
  showInRail(type: PointOfInterestType): (event: Event) => void;
}

/** One detector: its summary row (a disclosure) and its worst occurrences. */
function flagGroup(flag: RedFlag, open: boolean, ctx: FlagContext): TemplateResult {
  const occurrences = poisForFilter(
    ctx.source, flag.type, ctx.spawnThresholdUs, POI_WORST_N_DEFAULT,
  ).slice(0, OCCURRENCES_SHOWN);
  return html`<details class="d9-redflags-group" data-detector=${flag.type} ?open=${open}>
    <summary class="d9-redflags-group-head">
      ${isRanked(flag) ? rankedRow(flag) : countedRow(flag)}
    </summary>
    <ol class="d9-redflags-occurrences">
      ${occurrences.map(
        (poi) => html`<li>
          <button
            type="button"
            class="d9-redflags-occurrence"
            title=${`Jump to this ${kindLabel(poi.type)}`}
            @click=${ctx.jump(flag.type, poi)}
          >
            <span class="d9-redflags-occ-worker">${workerLabel(poi.worker)}</span>
            <span class="d9-redflags-occ-time">${relTimeLabel(poi.time, ctx.minTs)}</span>
            <span class="d9-redflags-occ-value">${durationLabel(poi)}</span>
          </button>
        </li>`,
      )}
    </ol>
    ${flag.count > occurrences.length
      ? html`<button type="button" class="d9-redflags-all" @click=${ctx.showInRail(flag.type)}>
          More in the issues rail
        </button>`
      : ""}
  </details>`;
}

function rankedRow(flag: RankedFlag): TemplateResult {
  const pct = Math.max(2, stallAxisPosition(flag.worstNs) * 100);
  const value = formatHumanDuration(flag.worstNs);
  return html`<span class="d9-redflags-row" data-tier=${severityTier(flag.worstNs)}>
    <span class="d9-redflags-kind">${kindLabel(flag.type)}</span>
    <span class="d9-redflags-track">
      ${STALL_AXIS_TICKS.map(
        (t) => html`<span class="d9-redflags-grid" style=${`left: ${stallAxisPosition(t.ns) * 100}%`}></span>`,
      )}
      <span class="d9-redflags-bar" style=${`width: ${pct}%`}></span>
    </span>
    <span class="d9-redflags-value">${value}</span>
  </span>`;
}

function countedRow(flag: RedFlag): TemplateResult {
  return html`<span class="d9-redflags-note">${redFlagLabel(flag)}</span>`;
}

function analysisButton(
  id: string,
  label: string,
  title: string,
  onClick: () => void,
): TemplateResult {
  return html`
    <button
      type="button"
      class="d9-toolbar-btn"
      id=${id}
      title=${title}
      aria-label=${title}
      @click=${onClick}
    >
      ${label}
    </button>
  `;
}

/** The info menu: demoted "Parse perf" + uninstrumented details. */
function infoMenu(
  trace: ParsedTrace,
  sourceLabel: string,
  uninstrumented: number,
  onToggle: (event: Event) => void,
): TemplateResult {
  const metadata = readSegmentMetadataEntries(trace);
  const infoTitle =
    metadata.length > 0
      ? "Trace details and segment metadata"
      : "Trace and load details (parse performance, uninstrumented tasks)";
  const workers = new Set(trace.tidToWorker.values()).size;
  const bounds = traceDisplayBounds(trace);
  const duration =
    bounds !== null ? formatHumanDuration(bounds.maxTs - bounds.minTs) : "-";
  return html`
    <details class="d9-info-menu" data-info-menu @toggle=${onToggle}>
      <summary
        class="d9-toolbar-btn d9-info-summary"
        title=${infoTitle}
        aria-label=${infoTitle}
      >
        ⓘ
      </summary>
      <div
        class=${metadata.length > 0
          ? "d9-info-menu-body d9-info-menu-body-wide"
          : "d9-info-menu-body"}
        role="group"
        aria-label="Trace details"
      >
        <div class="d9-info-grid">
          <div class="d9-info-heading">Load &amp; trace</div>
          <div class="d9-info-row"><span>source</span><span>${sourceLabel}</span></div>
          <div class="d9-info-row"><span>events</span><span>${trace.events.length.toLocaleString()}</span></div>
          <div class="d9-info-row"><span>workers</span><span>${workers}</span></div>
          <div class="d9-info-row"><span>duration</span><span>${duration}</span></div>
          <div class="d9-info-row"><span>truncated</span><span>${trace.truncated ? "yes" : "no"}</span></div>
          <div class="d9-info-note">
            Detailed fetch/parse timing (Parse perf) is recorded by the load
            pipeline.
          </div>
          ${uninstrumented > 0
            ? html`<div class="d9-info-heading">Uninstrumented</div>
                <div class="d9-info-row">
                  <span>tasks</span><span>${uninstrumented}</span>
                </div>
                <div class="d9-info-note">
                  Spawned via raw <code>tokio::spawn</code> (no wake tracking).
                  Use <code>dial9::spawn</code> for full data.
                </div>`
            : ""}
        </div>
        ${!trace.hasFullTaskCoverage
          ? html`<div class="d9-info-heading">Reduced fidelity</div>
              <div class="d9-info-note">
                Recorded without <code>--cfg tokio_unstable</code>. Poll events
                cover only tasks spawned through dial9's helpers
                (<code>spawn</code>, <code>spawn_in</code>,
                <code>block_on</code>, <code>spawn_with</code>), and the task
                list and blocking-call analysis are built from them. Task
                lifetimes and per-worker queue depth are unavailable.
              </div>`
          : ""}
        ${metadata.length > 0
          ? html`<div class="d9-info-heading" id="d9-segment-metadata-heading">
                Segment metadata
              </div>
              <table
                class="d9-info-metadata-table"
                aria-labelledby="d9-segment-metadata-heading"
              >
                <thead>
                  <tr><th scope="col">Key</th><th scope="col">Value</th></tr>
                </thead>
                <tbody>
                  ${metadata.map(
                    ([key, value]) => html`
                      <tr>
                        <td><code title=${key}>${key}</code></td>
                        <td><div class="d9-info-metadata-value">
                          <code title=${value}>${value}</code>
                          <button
                            type="button"
                            class="d9-kv-copy"
                            title="Copy value"
                            aria-label="Copy ${key}"
                            @click=${(event: MouseEvent) => void copyValue(event, value)}
                          >⎘</button>
                        </div></td>
                      </tr>
                    `,
                  )}
                </tbody>
              </table>`
          : ""}
      </div>
    </details>
  `;
}

// ── time display + range + goto ───────────────────────────────────────────

interface TimeHandlers {
  toggleTimeMode(): void;
  toggleTz(): void;
  onGotoKey(e: KeyboardEvent): void;
  setRange(): void;
  onClearRange(): void;
}

function timeTemplate(state: StoreState, h: TimeHandlers): TemplateResult {
  const { timeMode, tz } = state.uiPrefs;
  const hasTrace = state.trace.trace !== null;
  const rangeActive = state.trace.trace?.timeFiltered === true;
  return html`
    <button
      type="button"
      class="d9-toolbar-btn"
      id="d9-btn-time-mode"
      title="Toggle between relative offsets and wall-clock timestamps"
      aria-label="Toggle time display mode"
      @click=${h.toggleTimeMode}
    >
      Time: ${timeMode === "rel" ? "Relative" : "Absolute"}
    </button>
    ${timeMode === "abs"
      ? html`<button
          type="button"
          class="d9-toolbar-btn"
          id="d9-btn-tz-mode"
          title="Toggle between UTC and your local timezone"
          aria-label="Toggle timezone"
          @click=${h.toggleTz}
        >
          TZ: ${tz === "utc" ? "UTC" : "Local"}
        </button>`
      : ""}
    <label class="d9-goto-label">
      <span class="d9-sr-only">Go to time</span>
      <input
        type="text"
        class="d9-goto-input"
        data-goto-input
        placeholder="go to time (s or +s)"
        title="Jump the view to a time - absolute seconds, or +/- relative (press g to focus)"
        aria-label="Go to time (seconds, or +/- relative)"
        ?disabled=${!hasTrace}
        @keydown=${h.onGotoKey}
      />
    </label>
    <button
      type="button"
      class="d9-toolbar-btn"
      id="d9-btn-set-range"
      title="Filter the trace to the current view (re-parses to only events in range)"
      aria-label="Set time-range filter"
      ?disabled=${!hasTrace}
      @click=${h.setRange}
    >
      Set Range
    </button>
    <button
      type="button"
      class=${classMap({ "d9-toolbar-btn": true, "d9-hidden": !rangeActive })}
      id="d9-btn-clear-range"
      title="Remove the time-range filter and re-parse the full trace"
      aria-label="Clear time-range filter"
      @click=${h.onClearRange}
    >
      Clear Range
    </button>
  `;
}
