// The custom-events track component: the "events" row's template (legend chips
// + canvas) and its canvas paint. Everything reactive flows through the store:
// the name-chip filter writes uiPrefs.selectedEventNames, a click PINS the
// event (selection.pinnedEvent), a hover writes the guide-line timestamp
// (transient.hoverEventTs); the canvas redraws inside the shell's frame tick.
//
// Heavy derivations are cached: the trace-invariant event data in a
// store.derived over the trace slice; the per-frame render model memoized on
// its viewport inputs and the name-filter set identities, so a selection-only
// change (dimming) redraws with the SAME cached geometry; the per-event task
// resolver in a WeakMap, rebuilt only
// when the worker lanes change. The visible-event window is binary-searched at
// both edges.
//
// The overlay draws the hover guide line + pinned-event marker from the
// transient/selection slices this track dispatches; the inspector renders the
// event-KV sidebar. A segment stuck "oversized" makes the view unavoidably
// partial, so the canvas surfaces a "partial window" badge (point markers have
// no continuous edge to hatch, so only the oversized state is surfaced).

import { html, render, nothing, type TemplateResult } from "lit-html";
import { repeat } from "lit-html/directives/repeat.js";
import { classMap } from "lit-html/directives/class-map.js";
import { createCanvasSizer, makeColorAssigner } from "../../lib/canvas/index.js";
import type { CanvasSizer } from "../../lib/canvas/index.js";
import { formatFieldValue } from "../../lib/trace/index.js";
import { sharedWorkerSpans } from "../../lib/trace/derived.js";
import type {
  CustomTraceEvent,
  LaneSpans,
  ParsedTrace,
} from "../../lib/trace/index.js";
import type { ViewerStore } from "../../store/store.js";
import type { StoreState } from "../../types/state.js";
import { deriveAxisInputs, fmtAxisTick } from "./axis.js";
import { eventToggleOffPatch } from "./deselect.js";
import type { TrackSpec } from "../../lib/canvas/track-layout.js";
import {
  buildEventRenderModel,
  buildPinnedEvent,
  computeEventTrackData,
  eventHighlightTask,
  eventChipClick,
  eventChipState,
  eventFilterStatus,
  isSameCluster,
  resolveTaskForEvent,
  EVENT_DIM_FACTOR,
  type EventDrawBucket,
  type EventRenderModel,
  type EventTrackData,
} from "./events-model.js";

/** Height reserved for the legend strip above the event canvas. */
export const LEGEND_H = 26;

// Custom-events panel colors.
const CANVAS_BG = "#1a1a2e";
const EMPTY_TEXT = "#555";
const PARTIAL_LABEL = "#ffb3b3";
// Event-summary text color.
const INFO_FILL = "#aaa";

/** Derived worker lanes + ids for task resolution. */
interface WorkerLaneData {
  lanes: Record<number, LaneSpans>;
  workerIds: number[];
}

/** The handle tracks.ts + the shell drive. */
export interface EventsTrackController {
  /** The full `.d9-track` row template for the events track. */
  rowTemplate(track: TrackSpec): TemplateResult;
  /** Size + draw the event canvas. Called from sizeTracks inside the shell's
   *  frame tick. */
  paint(
    canvas: HTMLCanvasElement,
    drawW: number,
    trackHeight: number,
    dpr: number,
    viewStart: number,
    viewEnd: number,
  ): void;
  /** Tear down the tooltip element. */
  dispose(): void;
}

export function createEventsTrack(store: ViewerStore): EventsTrackController {
  // ── Derived caches ──────────────────────────────────────────────────────
  // Trace-invariant event data: recomputed only when the trace slice changes.
  const eventData = store.derived(["trace"], (s) =>
    computeEventTrackData(s.trace.trace?.customEvents),
  );
  // Worker poll lanes, for resolving the task/poll a custom event ran in.
  // Same trace-keyed invalidation.
  const workerLanes = store.derived(["trace"], (s) =>
    buildWorkerLaneData(s.trace.trace),
  );

  // Stable name -> color assignment for this track's lifetime. An independent
  // assigner from the spans track's.
  const colorOf = makeColorAssigner();

  // Per-event task resolver, memoized in a WeakMap and rebuilt only when the
  // worker lanes change.
  let taskCache: { key: WorkerLaneData; fn: (ev: CustomTraceEvent) => number | null } | null =
    null;

  // Per-frame render-model memo, keyed on the derived-data reference (trace
  // identity), the viewport inputs and the name-filter sets (by identity), so
  // a selection-only change (dimming) reuses the cached geometry but a
  // trace/viewport/filter change recomputes it. NOT keyed on the selection -
  // the draw applies the fade.
  let modelCache: {
    data: EventTrackData;
    key: string;
    selectedNames: ReadonlySet<string>;
    revealedNames: ReadonlySet<string>;
    model: EventRenderModel;
  } | null =
    null;
  // The buckets last painted, for canvas hit-testing (hover + click).
  let lastHits: readonly EventDrawBucket[] = [];
  // One tooltip element, created lazily.
  let tooltipEl: HTMLDivElement | null = null;
  let sizer: CanvasSizer<CanvasRenderingContext2D> | null = null;
  let sizerCanvas: HTMLCanvasElement | null = null;

  function state(): StoreState {
    return store.getState();
  }

  /** The memoized per-event task resolver bound to the current lanes. */
  function taskResolver(): (ev: CustomTraceEvent) => number | null {
    const laneData = workerLanes();
    if (taskCache !== null && taskCache.key === laneData) return taskCache.fn;
    const memo = new WeakMap<CustomTraceEvent, number | null>();
    const fn = (ev: CustomTraceEvent): number | null => {
      const cached = memo.get(ev);
      if (cached !== undefined) return cached;
      const t = resolveTaskForEvent(ev, laneData.lanes, laneData.workerIds);
      memo.set(ev, t);
      return t;
    };
    taskCache = { key: laneData, fn };
    return fn;
  }

  function renderModel(
    data: EventTrackData,
    s: StoreState,
    drawW: number,
    canvasH: number,
  ): EventRenderModel {
    const selectedNames = s.uiPrefs.selectedEventNames;
    const revealedNames = s.uiPrefs.revealedEventNames;
    // The name sets are replaced, never mutated, on every update, so set
    // identity is the cache key for the filter.
    const key = [s.viewport.viewStart, s.viewport.viewEnd, drawW, canvasH].join("|");
    if (
      modelCache !== null &&
      modelCache.data === data &&
      modelCache.key === key &&
      modelCache.selectedNames === selectedNames &&
      modelCache.revealedNames === revealedNames
    ) {
      return modelCache.model;
    }
    const model = buildEventRenderModel({
      data,
      viewStart: s.viewport.viewStart,
      viewEnd: s.viewport.viewEnd,
      drawW,
      canvasH,
      selectedNames,
      revealedNames,
      taskOf: taskResolver(),
      colorOf,
    });
    modelCache = { data, key, selectedNames, revealedNames, model };
    return model;
  }

  // ── Store dispatch helpers ─────────────────────────────────────────────

  function toggleName(name: string): void {
    const { selectedEventNames, revealedEventNames } = state().uiPrefs;
    store.update("uiPrefs", eventChipClick(name, selectedEventNames, revealedEventNames));
  }
  function clearNames(): void {
    store.update("uiPrefs", {
      selectedEventNames: new Set<string>(),
      revealedEventNames: new Set<string>(),
    });
  }

  /** Pin (or toggle off) a clicked cluster; see dispatchEventPin. */
  function pinCluster(bucket: EventDrawBucket): void {
    const laneData = workerLanes();
    dispatchEventPin(store, bucket, laneData.lanes, laneData.workerIds);
  }

  /** Dispatch (or clear) the hover guide-line timestamp (the overlay draws it). */
  function setHoverEvent(ts: number | null): void {
    dispatchHoverEvent(store, ts);
  }

  // ── Canvas paint ────────────────────────────────────────────────────────

  function paint(
    canvas: HTMLCanvasElement,
    drawW: number,
    trackHeight: number,
    dpr: number,
    _viewStart: number,
    _viewEnd: number,
  ): void {
    if (sizer === null || sizerCanvas !== canvas) {
      sizer = createCanvasSizer<CanvasRenderingContext2D>(canvas);
      sizerCanvas = canvas;
    }
    const canvasH = Math.max(0, trackHeight - LEGEND_H);
    const ctx = sizer.ensure(drawW, canvasH, dpr);
    const s = state();
    const data = eventData();
    const model = renderModel(data, s, drawW, canvasH);
    lastHits = model.buckets;
    const hlTask = eventHighlightTask(s.selection);
    const oversized = anyOversized(s.segments.segments);
    drawEventsCanvas(ctx, model, hlTask, drawW, canvasH, oversized, s.uiPrefs.selectedEventNames.size > 0);
    // Mirror the info readout to a DOM-queryable attribute for the row-walker,
    // matching the CPU track's `cpuReadout`.
    canvas.dataset["eventsInfo"] = model.info;
  }

  // ── Templates (legend chips + clear) ────────────────────────────────────

  function rowTemplate(track: TrackSpec): TemplateResult {
    const s = state();
    const data = eventData();
    const hasEvents = data.eventNames.length > 0;
    const selectedNames = s.uiPrefs.selectedEventNames;
    return html`
      <div
        class="d9-track d9-track--events"
        data-track-id=${track.id}
        style="height:${track.height}px"
      >
        <div class="d9-track-label d9-events-label" id="d9-track-label-events">
          <span class="d9-track-name">${track.label}</span>
        </div>
        <div class="d9-track-body d9-events-body">
          ${hasEvents
            ? legendTemplate(data, selectedNames, s.uiPrefs.revealedEventNames)
            : nothing}
          ${hasEvents
            ? html`<span class="d9-sr-only d9-events-status" role="status" aria-live="polite"
                >${eventFilterStatus(data.eventNames, selectedNames, s.uiPrefs.revealedEventNames)}</span
              >`
            : nothing}
          <div class="d9-events-canvas-wrap">
            <canvas
              class="d9-track-canvas d9-events-canvas"
              data-track-canvas=${track.id}
              aria-labelledby="d9-track-label-events"
              role="img"
              @click=${onCanvasClick}
              @mousemove=${onCanvasHover}
              @mouseleave=${onCanvasLeave}
            ></canvas>
          </div>
        </div>
      </div>
    `;
  }

  /** Name-chip legend + clear button (keyed template, not innerHTML). */
  function legendTemplate(
    data: EventTrackData,
    selectedNames: ReadonlySet<string>,
    revealedNames: ReadonlySet<string>,
  ): TemplateResult {
    return html`
      <div class="d9-events-legend" role="group" aria-label="Event name filter">
        ${selectedNames.size > 0 || revealedNames.size > 0
          ? html`<button
              class="d9-event-btn"
              type="button"
              title="Clear event-name filter"
              @click=${clearNames}
            >
              ✕ Clear
            </button>`
          : nothing}
        <span class="d9-event-chips">
          ${repeat(
            data.eventNames,
            (name) => name,
            (name) => {
              const { on: active, hiddenByDefault: hidden } = eventChipState(
                name,
                selectedNames,
                revealedNames,
              );
              return html`
                <button
                  class=${classMap({ "d9-event-chip": true, on: active, "hidden-default": hidden })}
                  type="button"
                  style="--chip:${colorOf(name)}"
                  title=${hidden ? "Hidden by default. Click to show these events too." : nothing}
                  aria-label=${hidden ? `${name} (hidden by default)` : nothing}
                  aria-pressed=${active ? "true" : "false"}
                  @click=${() => toggleName(name)}
                >
                  ${name}
                </button>
              `;
            },
          )}
        </span>
      </div>
    `;
  }

  // ── Canvas interaction (click + hover) ──────────────────────────────────

  function bucketAt(canvas: HTMLCanvasElement, ev: MouseEvent): EventDrawBucket | null {
    const rect = canvas.getBoundingClientRect();
    const mx = ev.clientX - rect.left;
    const my = ev.clientY - rect.top;
    for (let i = lastHits.length - 1; i >= 0; i--) {
      const h = lastHits[i]!;
      if (mx >= h.hitX && mx <= h.hitX + h.hitW && my >= h.y && my <= h.y + h.h) {
        return h;
      }
    }
    return null;
  }

  function onCanvasClick(ev: MouseEvent): void {
    const canvas = ev.currentTarget as HTMLCanvasElement;
    const bucket = bucketAt(canvas, ev);
    // A click that misses every tick does nothing (no clear).
    if (bucket !== null) pinCluster(bucket);
  }

  function onCanvasHover(ev: MouseEvent): void {
    const canvas = ev.currentTarget as HTMLCanvasElement;
    const bucket = bucketAt(canvas, ev);
    canvas.style.cursor = bucket !== null ? "pointer" : "default";
    if (bucket === null) {
      hideTooltip();
      setHoverEvent(null);
      return;
    }
    showTooltip(ev, bucket);
    // Guide line across the lanes at the hovered event's timestamp (the
    // overlay draws it from this slice).
    setHoverEvent(bucket.representative.timestamp);
  }

  function onCanvasLeave(ev: MouseEvent): void {
    (ev.currentTarget as HTMLCanvasElement).style.cursor = "default";
    hideTooltip();
    setHoverEvent(null);
  }

  function tooltip(): HTMLDivElement {
    if (tooltipEl === null) {
      tooltipEl = document.createElement("div");
      tooltipEl.className = "d9-event-tooltip";
      tooltipEl.setAttribute("role", "tooltip");
      document.body.appendChild(tooltipEl);
    }
    return tooltipEl;
  }

  function showTooltip(ev: MouseEvent, bucket: EventDrawBucket): void {
    const el = tooltip();
    const axis = deriveAxisInputs(state());
    const fmtTs = (ns: number): string => fmtAxisTick(axis, ns, false);
    render(tooltipContent(bucket, fmtTs), el);
    el.style.display = "block";
    // Place near the cursor, flipping above/left if it would overflow.
    const pad = 12;
    const rect = el.getBoundingClientRect();
    let x = ev.clientX + pad;
    let y = ev.clientY + pad;
    if (x + rect.width > window.innerWidth) x = ev.clientX - rect.width - pad;
    if (y + rect.height > window.innerHeight) y = ev.clientY - rect.height - pad;
    el.style.left = `${Math.max(0, x)}px`;
    el.style.top = `${Math.max(0, y)}px`;
  }

  function hideTooltip(): void {
    if (tooltipEl !== null) tooltipEl.style.display = "none";
  }

  function tooltipContent(
    bucket: EventDrawBucket,
    fmtTs: (ns: number) => string,
  ): TemplateResult {
    const taskLine =
      bucket.taskId != null
        ? html`<div>
            <span class="tt-k">Task:</span> 0x${bucket.taskId.toString(16)}
            <span class="tt-dim">(click to select)</span>
          </div>`
        : html`<div><span class="tt-dim">(click to inspect)</span></div>`;
    if (bucket.events.length === 1) {
      const ev = bucket.representative;
      const fields = Object.entries(ev.fields ?? {});
      return html`
        <div><span class="tt-k">Event:</span> ${ev.name}</div>
        ${fields.map(
          ([k, v]) => html`<div>
            <span class="tt-k">${k}:</span> ${formatFieldValue(v, ev.units?.[k])}
          </div>`,
        )}
        <div><span class="tt-k">@</span> ${fmtTs(ev.timestamp)}</div>
        ${taskLine}
      `;
    }
    const events = bucket.events;
    const first = events[0]!;
    const last = events[events.length - 1]!;
    const rangeEnd =
      last.timestamp !== first.timestamp ? html` – ${fmtTs(last.timestamp)}` : nothing;
    return html`
      <div><span class="tt-k">Cluster:</span> ${events.length} events</div>
      <div><span class="tt-k">Types:</span> ${topNames(events)}</div>
      <div><span class="tt-k">@</span> ${fmtTs(first.timestamp)}${rangeEnd}</div>
      ${taskLine}
    `;
  }

  function dispose(): void {
    if (tooltipEl !== null) {
      tooltipEl.remove();
      tooltipEl = null;
    }
  }

  return { rowTemplate, paint, dispose };
}

// ── Store dispatch (exported so the dispatch is testable without a DOM; the
//    controller's canvas handlers delegate here) ─────────

/**
 * Pin a clicked cluster to the selection slice, or toggle the pin off when the
 * SAME cluster is clicked again. Writes selection.pinnedEvent (the contract
 * the overlay marker + the inspector read) and clears any prior task/span
 * selection so the lanes show only this event's poll + marker. Does NOT draw
 * the marker (the overlay does).
 */
export function dispatchEventPin(
  store: ViewerStore,
  bucket: EventDrawBucket,
  lanes: Record<number, LaneSpans>,
  workerIds: readonly number[],
): void {
  const sel = store.getState().selection;
  const prior = sel.pinnedEvent;
  if (isSameCluster(prior, bucket)) {
    store.update("selection", eventToggleOffPatch(sel));
    return;
  }
  store.update("selection", {
    pinnedEvent: buildPinnedEvent(bucket, lanes, workerIds),
    selectedTaskId: null,
    spanFocus: null,
    focusedSpanId: null,
    taskDump: null,
  });
}

/**
 * Dispatch (or clear) the hovered custom-event timestamp for the guide line.
 * Writes transient.hoverEventTs; the overlay draws the orange guide from it.
 * Rides the transient channel, so it never redraws the full track column.
 * No-op when unchanged (avoids a redundant frame).
 */
export function dispatchHoverEvent(store: ViewerStore, ts: number | null): void {
  if (store.getState().transient.hoverEventTs !== ts) {
    store.update("transient", { hoverEventTs: ts });
  }
}

// ── Pure helpers (no store) ──────────────────────────────────────────────

/** Build the worker poll lanes + ids for task resolution. Empty when the trace
 *  has no events. */
function buildWorkerLaneData(trace: ParsedTrace | null): WorkerLaneData {
  if (trace === null || trace.maxTs === null) return { lanes: {}, workerIds: [] };
  const workerIds = [...new Set(trace.tidToWorker.values())];
  const lanes = sharedWorkerSpans(trace).workerSpans;
  return { lanes, workerIds };
}

/** Most-frequent-first "name xN" list, for cluster tooltips. */
function topNames(events: readonly CustomTraceEvent[], limit = 5): string {
  const counts = new Map<string, number>();
  for (const e of events) counts.set(e.name, (counts.get(e.name) ?? 0) + 1);
  return [...counts.entries()]
    .sort((a, b) => b[1] - a[1])
    .slice(0, limit)
    .map(([n, c]) => (c > 1 ? `${n} ×${c}` : n))
    .join(", ");
}

/** True when any segment is stuck "oversized": the view is unavoidably
 *  partial. Empty on the whole-trace path. */
function anyOversized(segments: ReadonlyMap<string, { state: string }>): boolean {
  for (const entry of segments.values()) {
    if (entry.state === "oversized") return true;
  }
  return false;
}

// ── Canvas draw (extracted so the render input is unit-testable) ──────────

/**
 * Draw the event marker ticks into `ctx` (already DPR-scaled + sized to drawW
 * x canvasH): each cluster is a colored tick whose alpha encodes cluster size,
 * faded to 20% when a task is highlighted and this cluster did NOT run on it
 * (the selection-driven dimming - a cheap redraw over the cached geometry).
 * Mixed-name clusters get a secondary-color bottom stripe. `hlTask` is the
 * highlighted task (null = no dimming); `hasNameFilter` only tunes the
 * empty-state message.
 */
export function drawEventsCanvas(
  ctx: CanvasRenderingContext2D,
  model: EventRenderModel,
  hlTask: number | null,
  drawW: number,
  canvasH: number,
  oversized: boolean,
  hasNameFilter: boolean,
): void {
  ctx.clearRect(0, 0, drawW, canvasH);
  ctx.fillStyle = CANVAS_BG;
  ctx.fillRect(0, 0, drawW, canvasH);
  if (drawW <= 0 || canvasH <= 0) return;

  if (model.emptyReason !== null) {
    ctx.fillStyle = EMPTY_TEXT;
    ctx.font = "12px sans-serif";
    ctx.textAlign = "left";
    const msg =
      model.emptyReason === "no-events"
        ? "No custom events"
        : "No events in view" +
          (hasNameFilter
            ? " (name filter active)"
            : model.hiddenInView > 0
              ? ` (${model.hiddenInView} hidden by default; click a dashed chip to show)`
              : "");
    ctx.fillText(msg, 10, Math.min(24, canvasH / 2));
    if (oversized) drawPartialBadge(ctx, drawW, canvasH);
    return;
  }

  for (const bucket of model.buckets) {
    let alpha = bucket.baseAlpha;
    if (hlTask != null && bucket.taskId !== hlTask) alpha *= EVENT_DIM_FACTOR;
    const left = bucket.px - bucket.w / 2;

    ctx.fillStyle = bucket.color;
    ctx.globalAlpha = alpha;
    ctx.fillRect(left, bucket.y, bucket.w, bucket.h);

    if (bucket.secondColor !== null) {
      ctx.fillStyle = bucket.secondColor;
      ctx.fillRect(left, bucket.y + bucket.h - 4, bucket.w, 4);
    }
  }
  ctx.globalAlpha = 1.0;

  // Info readout, top-right: `N events · M markers`.
  if (model.info.length > 0) {
    ctx.fillStyle = INFO_FILL;
    ctx.font = "10px sans-serif";
    ctx.textAlign = "right";
    ctx.fillText(model.info, Math.max(0, drawW - 6), 11);
    ctx.textAlign = "left";
  }

  // Surface a permanently-partial (oversized) window.
  if (oversized) drawPartialBadge(ctx, drawW, canvasH);
}

/** The "partial window" badge, mirroring the CPU track. */
function drawPartialBadge(
  ctx: CanvasRenderingContext2D,
  drawW: number,
  canvasH: number,
): void {
  ctx.globalAlpha = 1.0;
  ctx.fillStyle = PARTIAL_LABEL;
  ctx.font = "10px monospace";
  ctx.textAlign = "right";
  ctx.fillText("partial window", Math.max(0, drawW - 3), canvasH - 3);
  ctx.textAlign = "left";
}
