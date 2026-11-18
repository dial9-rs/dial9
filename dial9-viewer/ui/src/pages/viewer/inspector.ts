// The persistent inspector sidebar component: one mount(host, store) that
// renders the tabs (Task / Span / Poll / Event / Related / Stack) + the
// at-cursor readout, driven by the selection slice, and owns the P-row
// mechanics (resize -> uiPrefs.sidebarWidth + localStorage, tab families,
// body scroll, the "what is selected" line + Esc/clear affordance).
//
// The shell renders an EMPTY <aside class="d9-inspector"> landmark; this
// component renders its whole interior imperatively via lit-html into that
// aside, so the shell's declarative re-renders never clobber it (no child
// bindings on the aside). It re-renders on its OWN store subscription
// (selection / trace / uiPrefs / transient) inside the scheduler tick, and on
// local UI-state changes (tab switch, section toggle, load-more, frame expand)
// which render directly.
//
// The heavy derivations are the pure inspector-model plus consumed contracts:
// the Task-tab derivation, transient.atCursor (readout), selection.pinnedEvent
// (Event/Related KV), selection.taskDump (async-stack flamegraph), and
// selection.spawnedTasksRange + computeSpawnedTasks. Trace-invariant lookups
// are cached in a store.derived over the trace slice.

import { copyValue } from "../../components/copy-value.js";
import { html, render, nothing, type TemplateResult } from "lit-html";
import { classMap } from "lit-html/directives/class-map.js";
import { repeat } from "lit-html/directives/repeat.js";
import { keyed } from "lit-html/directives/keyed.js";
import { deriveLaneData } from "../../components/canvas/lanes/index.js";
import type { LaneData } from "../../components/canvas/lanes/index.js";
import {
  eventClusterPage,
  resolveTaskForEvent,
  selectClusterMember,
} from "./events-model.js";
import { computeQueueData, computeSpawnedTasks } from "./queue-model.js";
import type { QueueData } from "./queue-model.js";
import { createTaskDetailDerivation } from "./task-detail-track.js";
import type { TaskDetailData } from "./task-detail-model.js";
import { deriveAxisInputs, fmtAxisTick } from "./axis.js";
import { formatHumanDuration } from "../../lib/trace/index.js";
import type {
  CallframeSymbols,
  CustomTraceEvent,
} from "../../lib/trace/index.js";
import { ESC_PRIORITY } from "./esc-cascade.js";
import type { EscCascade } from "./esc-cascade.js";
import type { RegionAnalysisController } from "./region-analysis.js";
import type { ViewerStore } from "../../store/store.js";
import type {
  AtCursorReadout,
  Highlight,
  SelectionSlice,
  StoreState,
} from "../../types/state.js";
import { highlightSummary, highlightTitle } from "./poi.js";
import {
  INSPECTOR_TABS,
  autoActivateTab,
  buildEventDetail,
  buildPollDetail,
  buildRelated,
  buildSpanDetail,
  buildSpawnedTasksView,
  hasNoSelection,
  pollKey,
  pinnedDetailKey,
  preferredTab,
  resolveTaskDumpCaptures,
  selectionParts,
  tabAvailability,
  type FrameLine,
  type InspectorTab,
  type KvRow,
  type RelatedExpandState,
  type RelatedRow,
  type RelatedSection,
  type RelatedUiState,
  type SampleGroupView,
  type PollDetailView,
} from "./inspector-model.js";
import { createFlamegraphHost } from "./flamegraph-host.js";
import {
  buildTaskFlamegraphView,
  taskFlamegraphCacheSignature,
  type TaskFlamegraphView,
} from "./task-flamegraph-model.js";
import { meanLifetimeNs, spawnFamilyStats } from "./task-scope-model.js";
import { pollFlamegraphCacheSignature } from "./analysis-cache-signature.js";
import type { CustomEventStore } from "../../trace_parser.js";
import { DESELECT_PATCH, inspectorEscapePinPatch } from "./deselect.js";

/** Clamp bounds for the resize drag ([200px, 92vw]). */
const MIN_WIDTH = 200;
const MAX_WIDTH_VW = 0.92;
/** localStorage key for the persisted width. */
const WIDTH_KEY = "dial9.viewer.sidebarWidth";
/** Auto-narrow width on a fresh event pin. */
const EVENT_DEFAULT_WIDTH = 350;

const TAB_LABELS: Record<InspectorTab, string> = {
  task: "Task",
  span: "Span",
  poll: "Poll",
  event: "Event",
  related: "Related",
  stack: "Stack",
};

/** Callbacks the inspector needs from the page entry. */
export interface InspectorDeps {
  /** The esc-cascade to register the clear-selection surface into. */
  esc: EscCascade;
  /**
   * The region-analysis panel (flamegraph / blocking-calls / heap). The Stack
   * tab renders a binding-free `[data-region-host]` for a retained region
   * (sel.sidebarRange); this controller populates it imperatively and is synced
   * after every frame render. The inspector owns the Stack CONTAINER; the
   * region panel owns what opens.
   */
  regionPanel: RegionAnalysisController;
  /** Create directly when metadata is unambiguous, or prompt otherwise. */
  chartField(eventName: string, fieldName: string): void;
  /** True when the URL explicitly selected the initial inspector tab. */
  preserveInitialTab?: boolean;
  /** True when poll disclosure/section/zoom came explicitly from the URL. */
  preserveInitialPollView?: boolean;
  /** True when Related disclosure/correlation came explicitly from the URL. */
  preserveInitialRelatedView?: boolean;
  /** True when the URL explicitly owns the initial inspector width. */
  preserveInitialWidth?: boolean;
}

export interface MountedInspector {
  /** Tear down the store subscription + esc registration + drag listeners. */
  dispose(): void;
}

/** Trace-invariant lookups the inspector reads, cached over the trace slice. */
interface InspectorData {
  laneData: LaneData | null;
  customEvents: CustomEventStore;
  callframeSymbols: CallframeSymbols;
  queueData: QueueData;
  /** Enables the flamegraph's runtime filter dropdown; null before a trace. */
  runtimeWorkers: Map<string, number[]> | null;
}

/**
 * Mount the persistent inspector into `host` (the shell's empty aside), wired
 * to `store`. Returns teardown handles. Idempotent renders; a single mount per
 * page (like the other content components in main.ts).
 */
export function mountInspector(
  host: HTMLElement,
  store: ViewerStore,
  deps: InspectorDeps,
): MountedInspector {
  // ── Derived caches: rebuilt only when the trace slice is replaced ─────────
  const data = store.derived(["trace"], (s): InspectorData => {
    const trace = s.trace.trace;
    return {
      laneData: trace ? deriveLaneData(trace) : null,
      customEvents: trace?.customEvents ?? [],
      callframeSymbols: trace?.callframeSymbols ?? new Map(),
      queueData: computeQueueData(trace),
      runtimeWorkers: trace?.runtimeWorkers ?? null,
    };
  });
  const taskDetail = createTaskDetailDerivation(store);

  // Per-event task resolver, memoized in a WeakMap and rebuilt only when the
  // lane data changes.
  let taskCache: { key: LaneData; fn: (ev: CustomTraceEvent) => number | null } | null =
    null;
  function taskResolver(): (ev: CustomTraceEvent) => number | null {
    const ld = data().laneData;
    if (ld === null) return () => null;
    if (taskCache !== null && taskCache.key === ld) return taskCache.fn;
    const memo = new WeakMap<CustomTraceEvent, number | null>();
    const fn = (ev: CustomTraceEvent): number | null => {
      const cached = memo.get(ev);
      if (cached !== undefined) return cached;
      const t = resolveTaskForEvent(ev, ld.workerSpans, ld.workerIds);
      memo.set(ev, t);
      return t;
    };
    taskCache = { key: ld, fn };
    return fn;
  }

  // ── Selection reconciliation + widget lifecycle ─────────────────────────
  // Selection signatures and semantic anchor keys are implementation caches
  // only; every user-visible choice itself lives in state.view. Scalar keys
  // avoid retaining a prior parsed trace after Set/Clear Range.
  let lastSelParts: readonly string[] | null = null;
  let lastPollKey: string | null = null;
  let lastDetailEventKey: string | null = null;
  let preserveInitialTab = deps.preserveInitialTab === true;
  let preserveInitialPollView = deps.preserveInitialPollView === true;
  let preserveInitialRelatedView = deps.preserveInitialRelatedView === true;
  let applyingPollView = false;
  const pollFg = createFlamegraphHost({
    doc: host.ownerDocument,
    className: "d9-poll-fg",
    onZoom: () => {
      if (applyingPollView) return;
      const path = pollFg.instance()?.getZoomPath();
      if (path === undefined) return;
      store.update("view", {
        pollWorkerZoom: path.worker,
        pollOffworkerZoom: path.offworker,
      });
    },
  });
  const taskDumpFg = createFlamegraphHost({
    doc: host.ownerDocument,
    className: "d9-task-dump-fg",
  });
  const taskFg = createFlamegraphHost({
    doc: host.ownerDocument,
    className: "d9-task-fg",
  });
  const traceIds = new WeakMap<object, number>();
  let nextTraceId = 1;
  function traceId(trace: StoreState["trace"]["trace"]): number {
    if (trace === null) return 0;
    const existing = traceIds.get(trace);
    if (existing !== undefined) return existing;
    const id = nextTraceId++;
    traceIds.set(trace, id);
    return id;
  }
  // Related tab UI state; reset when the detail event changes.
  let relatedUi: RelatedUiState = { collapsed: {}, expand: {}, correlate: null };
  // Resize / persistence state. This is interaction bookkeeping, not visible
  // view state; the committed width itself lives in uiPrefs.
  let userResized = deps.preserveInitialWidth === true;

  // Seed persistence only when the URL did not explicitly own the width.
  // An explicit deep link must render identically regardless of recipient
  // localStorage and must not be auto-narrowed by its initial event anchor.
  const storedWidth = userResized ? null : readStoredWidth();
  if (storedWidth !== null) {
    userResized = true;
    if (storedWidth !== store.getState().uiPrefs.sidebarWidth) {
      store.update("uiPrefs", { sidebarWidth: storedWidth });
    }
  }

  function state(): StoreState {
    return store.getState();
  }

  // ── Selection-driven tab activation (re-scope in the same action) ─────────

  /** React to a genuinely-new selection: reset per-selection UI, auto-activate. */
  function reconcileSelection(sel: SelectionSlice): void {
    const parts = selectionParts(sel);
    const prevParts = lastSelParts;
    if (prevParts !== null && parts.join("|") === prevParts.join("|")) return;
    lastSelParts = parts;

    const patch: Partial<StoreState["view"]> = {};
    const nextPollKey = pollKey(sel.pollDetail);
    if (nextPollKey !== lastPollKey) {
      if (preserveInitialPollView && lastPollKey === null && sel.pollDetail !== null) {
        preserveInitialPollView = false;
      } else {
        patch.expandedPollGroups = new Set<string>();
        patch.pollFlamegraphSection = "cpu";
        patch.pollWorkerZoom = [];
        patch.pollOffworkerZoom = [];
      }
      lastPollKey = nextPollKey;
    }
    const detailEvent = sel.pinnedEvent?.detailEvent ?? null;
    const nextDetailEventKey = pinnedDetailKey(sel.pinnedEvent);
    if (nextDetailEventKey !== lastDetailEventKey) {
      if (preserveInitialRelatedView && lastDetailEventKey === null && detailEvent !== null) {
        preserveInitialRelatedView = false;
      } else {
        patch.relatedCollapsed = {};
        patch.relatedExpand = {};
        patch.relatedCorrelate = null;
      }
      lastDetailEventKey = nextDetailEventKey;
    }

    const pref = preferredTab(sel);
    if (preserveInitialTab) {
      // The inspector mounts before trace-dependent URL anchors resolve. Keep
      // the explicit tab through empty/trace-only renders and consume the
      // preservation only when the first actual selection arrives.
      if (pref !== null) preserveInitialTab = false;
    } else {
      const next = autoActivateTab(prevParts, parts, state().view.inspectorTab, sel);
      if (next !== null) patch.inspectorTab = next;
    }
    if (Object.keys(patch).length > 0) store.update("view", patch);

    // Auto-narrow on a fresh single-event pin, unless the user set a width.
    if (!userResized && pref === "event") {
      applyWidth(EVENT_DEFAULT_WIDTH, false);
    }
  }

  // ── Timestamp formatters (honor the rel/abs time mode) ───────────────────

  function formatters(): { fmtTs: (ns: number) => string; fmtDelta: (ns: number) => string } {
    const axis = deriveAxisInputs(state());
    const fmtTs = (ns: number): string => fmtAxisTick(axis, ns, false);
    const fmtDelta = (ns: number): string =>
      (ns >= 0 ? "+" : "-") + formatHumanDuration(Math.abs(ns));
    return { fmtTs, fmtDelta };
  }

  // ── Render ────────────────────────────────────────────────────────────────
  //
  // Two render targets so the transient channel stays cheap: the FRAME (status
  // + tabs + body, incl. the heavy Poll/Related derivations) re-renders only on
  // trace/selection/uiPrefs changes; the at-cursor READOUT re-renders on the
  // high-frequency `transient` channel into its own host, so a hover never
  // re-runs buildPollDetail/buildRelated. The readout host is a binding-free
  // node inside the frame template, so a frame re-render leaves its imperative
  // content intact.

  /** Full frame render (non-transient). Also refreshes the readout host. */
  function renderFrame(): void {
    const s = state();
    reconcileSelection(s.selection);
    host.style.width = `${s.uiPrefs.sidebarWidth}px`;
    render(frameTemplate(s), host);
    renderReadout();
    // Populate the Stack tab's region-analysis host. Idempotent + a no-op
    // unless the Stack tab is showing a retained region; runs after the frame
    // render so the `[data-region-host]` node exists.
    deps.regionPanel.sync();
    // Same, for the Poll tab's flamegraph: the host node exists only after the
    // render above.
    syncPollFlamegraph(s);
    // A task-dump click also renders a flamegraph in the Stack tab from the
    // selection stored by the task-detail track.
    syncTaskDumpFlamegraph(s);
    // And the Task tab's own scope flamegraph.
    syncTaskFlamegraph(s);
  }

  /** Readout-only render (transient channel; the at-moment surface). */
  function renderReadout(): void {
    const slot = host.querySelector<HTMLElement>(".d9-atcursor-host");
    if (slot === null) return;
    render(readoutTemplate(state().transient.atCursor), slot);
  }

  function frameTemplate(s: StoreState): TemplateResult {
    const avail = tabAvailability(s.selection);
    return html`
      <div
        class="d9-inspector-resize"
        role="separator"
        aria-orientation="vertical"
        aria-label="Resize inspector"
        @mousedown=${onResizeDown}
      ></div>
      <div class="d9-inspector-inner">
        ${statusTemplate(s.selection)}
        ${poiCardTemplate(s.selection.highlight, s.viewport.minTs)}
        <div class="d9-atcursor-host"></div>
        <div class="d9-inspector-tabs" role="tablist" aria-label="Inspector tabs">
          ${INSPECTOR_TABS.map((t) => tabButton(t, avail[t]))}
        </div>
        <div
          class="d9-inspector-body"
          role="tabpanel"
          aria-label="${TAB_LABELS[s.view.inspectorTab]} detail"
          tabindex="0"
        >
          ${bodyTemplate(s)}
        </div>
      </div>
    `;
  }

  function tabButton(tab: InspectorTab, enabled: boolean): TemplateResult {
    const on = tab === state().view.inspectorTab;
    return html`<button
      type="button"
      class=${classMap({ "d9-inspector-tab": true, on, disabled: !enabled })}
      role="tab"
      aria-selected=${on ? "true" : "false"}
      ?disabled=${!enabled}
      @click=${() => selectTab(tab)}
    >
      ${TAB_LABELS[tab]}
    </button>`;
  }

  /**
   * The issues-rail jump marker's facts. Above the tabs rather than inside one:
   * a descheduled worker period is neither a task nor a poll, so every tab is
   * the wrong home for it, and it is a standing annotation like the status line
   * rather than something the user tabs to.
   */
  function poiCardTemplate(
    highlight: Highlight | null,
    minTs: number,
  ): TemplateResult | typeof nothing {
    if (highlight === null) return nothing;
    const card = highlightSummary(highlight, minTs);
    return html`
      <div class="d9-poi-card" role="group" aria-label="Selected issue">
        <div class="d9-poi-card-title">${card.title}</div>
        ${card.rows.map(
          (r) => html`<div class="d9-poi-card-row">
            <span>${r.label}</span><span>${r.value}</span>
          </div>`,
        )}
      </div>
    `;
  }

  // ── "What is selected" line + explicit clear affordance ──────────────────

  function statusTemplate(sel: SelectionSlice): TemplateResult {
    const label = selectionLabel(sel);
    const empty = hasNoSelection(sel);
    return html`
      <div class="d9-inspector-status" role="status">
        <span class="d9-inspector-sel">${label}</span>
        ${empty
          ? nothing
          : html`<button
              type="button"
              class="d9-inspector-clear"
              title="Clear selection (Esc)"
              aria-label="Clear selection"
              @click=${clearSelection}
            >
              ✕ clear
            </button>`}
      </div>
    `;
  }

  function selectionLabel(sel: SelectionSlice): string {
    if (sel.pollDetail !== null) {
      return `Poll ${formatHumanDuration(sel.pollDetail.end - sel.pollDetail.start)} selected`;
    }
    if (sel.pinnedEvent !== null) {
      const p = sel.pinnedEvent;
      return p.events.length > 1
        ? `Cluster of ${p.events.length} events selected`
        : `Event ${p.name} selected`;
    }
    if (sel.taskDump !== null) {
      const count = sel.taskDump.timestamps.length;
      return `Task dump trace selected · ${count} capture${count === 1 ? "" : "s"}`;
    }
    if (state().view.inspectorTab !== "span") {
      if (sel.spawnedTasksRange !== null) return "Spawn-range selected";
      if (sel.sidebarRange !== null) return "Region selected";
    }
    if (sel.focusedSpanId !== null) {
      const name = data().laneData?.spanByIdSingle.get(sel.focusedSpanId)?.spanName;
      return `Span ${name ?? sel.focusedSpanId} selected · Esc clears`;
    }
    // Last of the ranges, mirroring the overlay's own precedence: a retained
    // region analysis is what the user is doing now, this is a passive marker.
    // Terse on purpose - the card right below carries the numbers, and the box
    // caption carries them again on the canvas.
    if (sel.highlight !== null) {
      // "W0 descheduled period selected" for a detector's finding; a linked
      // region has no period to name, so it just says what is marked.
      return sel.highlight.source === null
        ? `${highlightTitle(sel.highlight)} · Esc clears`
        : `${highlightTitle(sel.highlight)} period selected`;
    }
    if (sel.selectedTaskId !== null) {
      return `Task 0x${sel.selectedTaskId.toString(16)} selected · Esc clears`;
    }
    return "No selection";
  }

  // ── At-cursor readout: the ONE at-moment surface ─────────────────────────

  function readoutTemplate(readout: AtCursorReadout | null): TemplateResult {
    if (readout === null) {
      return html`<div class="d9-atcursor" aria-label="At-cursor stats">
        <span class="d9-atcursor-empty">Hover the timeline for at-cursor stats</span>
      </div>`;
    }
    const num = (v: number | null): string => (v !== null ? String(v) : "-");
    const cov =
      readout.coverage === "truncated"
        ? html`<span class="d9-atcursor-warn">partial window</span>`
        : readout.coverage === "oversized"
          ? html`<span class="d9-atcursor-warn">oversized segment</span>`
          : nothing;
    return html`
      <div class="d9-atcursor" aria-label="At-cursor stats">
        <span class="d9-atcursor-title">at cursor</span>
        <span class="k">worker</span><span class="v">${num(readout.workerId)}</span>
        <span class="k">global Q</span><span class="v">${num(readout.globalQueue)}</span>
        <span class="k">local max</span><span class="v">${num(readout.localMax)}</span>
        ${readout.activeTaskCount !== null
          ? html`<span class="k">active tasks</span><span class="v"
                >${readout.activeTaskCount}</span
              >`
          : nothing}
        ${cov}
      </div>
    `;
  }

  // ── Tab body ──────────────────────────────────────────────────────────────

  function bodyTemplate(s: StoreState): TemplateResult {
    switch (s.view.inspectorTab) {
      case "task":
        return taskTemplate(taskDetail());
      case "span":
        return spanTemplate(s.selection);
      case "poll":
        return pollTemplate(s.selection);
      case "event":
        return eventTemplate(s.selection);
      case "related":
        return relatedTemplate(s.selection);
      case "stack":
        return stackTemplate(s.selection);
    }
  }

  // ── Task tab ──────────────────────────────────────────────────────────────

  function taskTemplate(d: TaskDetailData): TemplateResult {
    if (d.taskId === null || !d.hasPolls) {
      return html`<p class="d9-inspector-hint">
        Click a task in the worker lanes to inspect its polls, wakes, and
        lifetime here.
      </p>`;
    }
    return html`
      <div class="d9-task-detail">
        <div class="d9-task-detail-head">
          Task 0x${d.taskId.toString(16)}
          ${d.isInstrumented
            ? nothing
            : html`<span class="d9-badge" title="Spawned via raw tokio::spawn"
                >uninstrumented</span
              >`}
        </div>
        ${d.spawnLocation != null ? kv("spawn", d.spawnLocation) : nothing}
        ${taskScopeControls(d)}
        ${offFamilyNote(d)}
        ${showsFamily(d) ? familyStats(d) : singleTaskStats(d)}
        ${taskFlamegraphBody(d)}
      </div>
    `;
  }

  /** The selected task's own numbers. */
  function singleTaskStats(d: TaskDetailData): TemplateResult {
    return html`
      ${kv("polls", String(d.pollCount))}
      ${d.isInstrumented ? kv("wakes", String(d.wakeCount)) : nothing}
      ${d.lifetimeNs != null ? kv("lifetime", formatHumanDuration(d.lifetimeNs)) : nothing}
      ${kv("status", d.hasTerminate ? "completed ✓" : "running")}
      ${d.taskDumps.length > 0
        ? kv("idle stacks", `${d.taskDumps.length} captured (flamegraph)`)
        : nothing}
    `;
  }

  /**
   * The same block for the whole spawn location. Every row here describes the
   * family, so the tab never mixes one task's numbers with the family's
   * flamegraph below them.
   */
  function familyStats(d: TaskDetailData): TemplateResult {
    const trace = state().trace.trace;
    const pin = state().selection.scopedSpawnLoc;
    if (trace === null || pin === null) return singleTaskStats(d);
    const f = spawnFamilyStats(trace, pin);
    const mean = meanLifetimeNs(f);
    const longestOwner =
      f.longestPollTaskId !== null ? ` (0x${f.longestPollTaskId.toString(16)})` : "";
    return html`
      ${kv("tasks", String(f.taskCount))}
      ${kv("polls", String(f.pollCount))}
      ${kv("total poll time", formatHumanDuration(f.totalPollNs))}
      ${f.longestPollTaskId !== null
        ? kv("longest poll", `${formatHumanDuration(f.longestPollNs)}${longestOwner}`)
        : nothing}
      ${mean !== null
        ? kv(
            "mean lifetime",
            `${formatHumanDuration(mean)} over ${f.lifetimeKnownCount} of ${f.taskCount}`,
          )
        : nothing}
      ${f.runningCount > 0 ? kv("still running", String(f.runningCount)) : nothing}
    `;
  }

  /**
   * The scope switch: pin this task's spawn location, or clear the pin.
   *
   * "All from spawn" reads as active only when the pin IS this task's location.
   * With a pin held on some other location the tab describes the selected task,
   * so neither the family view nor a second family is implied here - the pin
   * itself is surfaced by offFamilyNote instead.
   */
  function taskScopeControls(d: TaskDetailData): TemplateResult {
    const family = showsFamily(d);
    const groupable = d.spawnLocation != null;
    const btn = (
      on: boolean,
      label: string,
      title: string,
      disabled: boolean,
      onClick: () => void,
    ): TemplateResult => html`<button
      type="button"
      class=${classMap({ "d9-task-scope-btn": true, on })}
      aria-pressed=${on ? "true" : "false"}
      ?disabled=${disabled}
      title=${title}
      @click=${onClick}
    >
      ${label}
    </button>`;
    return html`
      <div class="d9-task-scope">
        <span class="d9-task-scope-switch" role="group" aria-label="Task scope">
          ${btn(!family, "This task", "Look at this task alone", false, () =>
            setPin(null),
          )}
          ${btn(
            family,
            "All from spawn",
            groupable
              ? "Pin this spawn location: filter the task list to it, tint its tasks, and fold their samples together"
              : "This task has no recorded spawn location to group by",
            !groupable,
            () => setPin(d.spawnLocation),
          )}
        </span>
      </div>
    `;
  }

  /**
   * Shown when a pin is held on a location the selected task is not from. The
   * rail and the lanes still answer for the pinned family, so the tab has to
   * say why its own numbers do not.
   */
  function offFamilyNote(d: TaskDetailData): TemplateResult | typeof nothing {
    const pin = state().selection.scopedSpawnLoc;
    if (pin === null || showsFamily(d)) return nothing;
    return html`
      <div class="d9-task-offfamily">
        <span
          >Pinned to <bdi>${pin}</bdi>, which this task is not from. The lanes
          and the task list still show that family.</span
        >
        <button
          type="button"
          class="d9-task-offfamily-clear"
          title="Clear the pinned spawn location"
          @click=${() => setPin(null)}
        >
          Unpin
        </button>
      </div>
    `;
  }

  /** Whether the tab describes the pinned family rather than the one task. */
  function showsFamily(d: TaskDetailData): boolean {
    const pin = state().selection.scopedSpawnLoc;
    return pin !== null && pin === d.spawnLocation;
  }

  function setPin(location: string | null): void {
    if (state().selection.scopedSpawnLoc === location) return;
    store.update("selection", { scopedSpawnLoc: location });
  }

  /**
   * The CPU profile for the active scope. Always rendered: it is the tab's only
   * expandable surface, so a toggle bought a click and no choice.
   *
   * `[data-task-fg-host]` is binding-free so the post-render sync can own the
   * canvas without lit-html reconciling it away (same technique as the poll and
   * region hosts).
   */
  function taskFlamegraphBody(d: TaskDetailData): TemplateResult {
    const view = taskFlamegraphViewFor(d);
    if (view.samples.length === 0) {
      return html`<p class="d9-inspector-hint" id="d9-task-fg">
        No CPU samples were captured for
        ${view.isFamily ? "these tasks" : "this task"}.
      </p>`;
    }
    const scopeNote = view.isFamily
      ? `${view.taskCount} task${view.taskCount === 1 ? "" : "s"} from this spawn location`
      : "this task only";
    return html`
      <div class="d9-task-fg-note">
        ${view.samples.length} sample${view.samples.length === 1 ? "" : "s"} ·
        ${scopeNote}
      </div>
      <div class="d9-task-fg-host" id="d9-task-fg" data-task-fg-host></div>
    `;
  }

  /**
   * The Task tab's scope view, memoized on the inputs that determine it.
   *
   * Both the template and the post-render sync need the view, and the
   * spawn-location scope is a full pass over `trace.cpuSamples` - millions of
   * them on a large trace. Without this, every frame the inspector re-renders
   * for (a selection change, a sidebar-resize drag) pays that pass twice.
   */
  let taskFgView: { sig: string; view: TaskFlamegraphView } | null = null;
  function taskFlamegraphViewFor(d: TaskDetailData): TaskFlamegraphView {
    const trace = state().trace.trace;
    const pin = state().selection.scopedSpawnLoc;
    const sig = [
      trace === null ? 0 : traceId(trace),
      d.taskId,
      pin ?? "",
      d.spawnLocation ?? "",
    ].join("|");
    if (taskFgView !== null && taskFgView.sig === sig) return taskFgView.view;
    const view = buildTaskFlamegraphView(trace, d.taskId, d.polls, pin);
    taskFgView = { sig, view };
    return view;
  }

  function kv(k: string, v: string): TemplateResult {
    return html`<div class="d9-kv"><span class="k">${k}</span><span class="v">${v}</span></div>`;
  }

  // ── Span tab ──────────────────────────────────────────────────────────────

  function spanTemplate(sel: SelectionSlice): TemplateResult {
    const d = data();
    const { fmtTs } = formatters();
    const view = buildSpanDetail(
      sel,
      {
        allSpans: d.laneData?.allSpans ?? [],
        columnarSpans: d.laneData?.columnarSpans,
      },
      fmtTs,
    );
    if (view === null) {
      return html`<p class="d9-inspector-hint">
        Click a span in the spans track to see its fields here.
      </p>`;
    }
    return html`
      <div class="d9-span-detail">
        <div class="d9-span-title">${view.title}</div>
        ${view.rows.map(spanRow)}
      </div>
    `;
  }

  function spanRow(row: KvRow): TemplateResult {
    return html`<div class="d9-kv-row d9-span-row">
      <span class="k">${row.key}</span><span class="v">${row.value}</span>
      <button
        type="button"
        class="d9-kv-copy"
        title="Copy value"
        aria-label="Copy ${row.key}"
        @click=${(e: MouseEvent) => copyValue(e, row.value)}
      >
        ⎘
      </button>
    </div>`;
  }

  // ── Poll Detail tab ──────────────────────────────────────────────────────

  function pollTemplate(sel: SelectionSlice): TemplateResult {
    const poll = sel.pollDetail;
    if (poll === null) {
      return html`<p class="d9-inspector-hint">
        Click a poll carrying CPU or scheduling samples to see its blocking
        calls and CPU profile here.
      </p>`;
    }
    const view = buildPollDetail(poll, data().callframeSymbols);
    const hasStacks = view.schedGroups.length > 0 || view.cpuGroups.length > 0;
    const asFlame = state().uiPrefs.stacksAsFlamegraph;
    return html`
      <div class="d9-poll-detail">
        <div class="d9-poll-title">
          <span>${view.title}</span>
          ${hasStacks ? stacksViewToggle(asFlame) : nothing}
        </div>
        ${!hasStacks
          ? html`<p class="d9-inspector-hint">No samples captured for this poll.</p>`
          : asFlame
            ? pollFlamegraphBody(view)
            : pollListBody(view)}
      </div>
    `;
  }

  /** The list ⇄ flamegraph switch shown on any stack-carrying view. Flips the
   *  persisted uiPrefs pref, so every stack surface changes together and the
   *  choice outlives the selection. */
  function stacksViewToggle(asFlame: boolean): TemplateResult {
    return html`<span class="d9-stacks-view" role="group" aria-label="Stack view">
      <button
        type="button"
        class=${classMap({ "d9-stacks-view-btn": true, on: !asFlame })}
        aria-pressed=${!asFlame ? "true" : "false"}
        title="Show samples as a grouped list"
        @click=${() => store.update("uiPrefs", { stacksAsFlamegraph: false })}
      >
        List
      </button>
      <button
        type="button"
        class=${classMap({ "d9-stacks-view-btn": true, on: asFlame })}
        aria-pressed=${asFlame ? "true" : "false"}
        title="Show samples as a flamegraph"
        @click=${() => store.update("uiPrefs", { stacksAsFlamegraph: true })}
      >
        Flame
      </button>
    </span>`;
  }

  function pollListBody(view: PollDetailView): TemplateResult {
    return html`
      ${view.schedGroups.length > 0
        ? html`<div class="d9-poll-sched-head">
              ⚠ Blocking during poll (${view.schedCount} sched
              event${view.schedCount > 1 ? "s" : ""})
            </div>
            ${view.schedGroups.map((g, i) => sampleGroup(g, "sched", i))}`
        : nothing}
      ${view.cpuGroups.length > 0
        ? html`${view.schedCount > 0
              ? html`<div class="d9-poll-cpu-head">
                  CPU Profile (${view.cpuCount} sample${view.cpuCount > 1 ? "s" : ""})
                </div>`
              : nothing}
            ${view.cpuGroups.map((g, i) => sampleGroup(g, "cpu", i))}`
        : nothing}
    `;
  }

  /**
   * Flamegraph mode for the poll's samples. One instance can show one tree, so
   * when a poll carries BOTH cpu and sched samples a small section switch picks
   * which feeds the canvas; the switch is hidden when only one kind exists. The
   * `[data-poll-fg-host]` node is binding-free so the post-render sync can own
   * the canvas without lit-html reconciling it away (same technique as the
   * region host).
   */
  function pollFlamegraphBody(view: PollDetailView): TemplateResult {
    const hasCpu = view.cpuSamplesRaw.length > 0;
    const hasSched = view.schedSamplesRaw.length > 0;
    const section = activePollFgSection(view);
    return html`
      ${hasCpu && hasSched
        ? html`<div class="d9-poll-fg-sections" role="tablist">
            <button
              type="button"
              class=${classMap({ "d9-poll-fg-section": true, on: section === "cpu" })}
              role="tab"
              aria-selected=${section === "cpu" ? "true" : "false"}
              @click=${() => setPollFgSection("cpu")}
            >
              CPU (${view.cpuCount})
            </button>
            <button
              type="button"
              class=${classMap({ "d9-poll-fg-section": true, on: section === "sched" })}
              role="tab"
              aria-selected=${section === "sched" ? "true" : "false"}
              @click=${() => setPollFgSection("sched")}
            >
              Blocking (${view.schedCount})
            </button>
          </div>`
        : nothing}
      <div class="d9-poll-fg-host" data-poll-fg-host></div>
    `;
  }

  /** The section actually rendered: the stored choice when its samples exist,
   *  else whichever kind the poll has (a poll can carry only one). */
  function activePollFgSection(view: PollDetailView): "cpu" | "sched" {
    const pollFgSection = state().view.pollFlamegraphSection;
    if (pollFgSection === "cpu" && view.cpuSamplesRaw.length > 0) return "cpu";
    if (pollFgSection === "sched" && view.schedSamplesRaw.length > 0) return "sched";
    return view.cpuSamplesRaw.length > 0 ? "cpu" : "sched";
  }

  function setPollFgSection(section: "cpu" | "sched"): void {
    if (state().view.pollFlamegraphSection === section) return;
    store.update("view", { pollFlamegraphSection: section });
  }

  /**
   * Feed the poll flamegraph after the frame render (the host node exists only
   * then). A no-op unless the Poll tab is active in flame mode with samples; on
   * the list path or other tabs it detaches so the widget parks with its
   * removed host, exactly like the region panel.
   */
  function syncPollFlamegraph(s: StoreState): void {
    const poll = s.selection.pollDetail;
    if (s.view.inspectorTab !== "poll" || poll === null || !s.uiPrefs.stacksAsFlamegraph) {
      pollFg.detach();
      return;
    }
    const hostEl = host.querySelector<HTMLElement>("[data-poll-fg-host]");
    if (hostEl === null) {
      pollFg.detach();
      return;
    }
    const view = buildPollDetail(poll, data().callframeSymbols);
    const section = activePollFgSection(view);
    const samples = section === "cpu" ? view.cpuSamplesRaw : view.schedSamplesRaw;
    if (samples.length === 0) {
      pollFg.detach();
      return;
    }
    const d = data();
    const sig = pollFlamegraphCacheSignature({
      trace: s.trace.trace,
      poll,
      section,
      sampleCount: samples.length,
    });
    pollFg.sync({
      hostEl,
      sig,
      apply: (instance) => {
        instance.setData(samples, d.callframeSymbols, {
          exportTitle: `${section === "cpu" ? "CPU" : "Blocking"} - ${view.title}`,
          runtimeWorkers: d.runtimeWorkers,
        });
        applyingPollView = true;
        try {
          instance.applyViewState(
            {
              ...(s.view.pollWorkerZoom.length > 0
                ? { workerZoom: s.view.pollWorkerZoom }
                : {}),
              ...(s.view.pollOffworkerZoom.length > 0
                ? { offworkerZoom: s.view.pollOffworkerZoom }
                : {}),
            },
            { silent: true },
          );
        } finally {
          applyingPollView = false;
        }
        const actual = instance.getZoomPath();
        if (
          actual.worker.join("\t") !== s.view.pollWorkerZoom.join("\t") ||
          actual.offworker.join("\t") !== s.view.pollOffworkerZoom.join("\t")
        ) {
          store.update("view", {
            pollWorkerZoom: actual.worker,
            pollOffworkerZoom: actual.offworker,
          });
        }
      },
    });
  }

  function syncTaskDumpFlamegraph(s: StoreState): void {
    const selected = s.selection.taskDump;
    if (s.view.inspectorTab !== "stack" || selected === null) {
      taskDumpFg.detach();
      return;
    }
    const hostEl = host.querySelector<HTMLElement>("[data-task-dump-fg-host]");
    if (hostEl === null) {
      taskDumpFg.detach();
      return;
    }
    const dumps = resolveTaskDumpCaptures(s.trace.trace, selected);
    const samples = dumps.map((dump) => ({
      callchain: dump.callchain,
      workerId: 0,
    }));
    if (samples.length === 0) {
      taskDumpFg.detach();
      return;
    }
    const count = samples.length;
    const sig = `${traceId(s.trace.trace)}:${selected.taskId}:${selected.timestamps.join(",")}`;
    taskDumpFg.sync({
      hostEl,
      sig,
      apply: (instance) =>
        instance.setData(samples, data().callframeSymbols, {
          exportTitle: `Waiting on — ${count} async stack capture${count === 1 ? "" : "s"}`,
        }),
    });
  }

  /**
   * Feed the Task tab's flamegraph after the frame render (the host node exists
   * only then). A no-op unless the Task tab is showing a scope with samples;
   * otherwise it detaches, so the widget parks with its removed host exactly
   * like the poll and region hosts.
   */
  function syncTaskFlamegraph(s: StoreState): void {
    if (s.view.inspectorTab !== "task") {
      taskFg.detach();
      return;
    }
    const hostEl = host.querySelector<HTMLElement>("[data-task-fg-host]");
    if (hostEl === null) {
      taskFg.detach();
      return;
    }
    const d = taskDetail();
    const view = taskFlamegraphViewFor(d);
    if (view.samples.length === 0) {
      taskFg.detach();
      return;
    }
    const sig = taskFlamegraphCacheSignature({
      traceId: traceId(s.trace.trace),
      taskId: d.taskId,
      isFamily: view.isFamily,
      pin: s.selection.scopedSpawnLoc,
      sampleCount: view.samples.length,
    });
    taskFg.sync({
      hostEl,
      sig,
      apply: (instance) =>
        instance.setData(view.samples, data().callframeSymbols, {
          exportTitle: view.title,
          runtimeWorkers: data().runtimeWorkers,
        }),
    });
  }

  function sampleGroup(g: SampleGroupView, kind: "sched" | "cpu", idx: number): TemplateResult {
    const key = `${kind}-${idx}`;
    const expanded = state().view.expandedPollGroups.has(key);
    return html`
      <div class=${classMap({ "d9-sample-group": true, sched: kind === "sched", cpu: kind === "cpu" })}>
        <div class="d9-sample-head">
          <span class="d9-sample-count">${g.count}×</span>
          <span class="d9-sample-leaf">${g.leaf}</span>
          <span class="d9-sample-pct">(${g.pct}%)</span>
          ${kind === "sched"
            ? html`<span class="d9-sample-bar" style="width:${g.barW}px"></span>`
            : nothing}
        </div>
        ${g.headFrames.map((f, i) => frameRow(f, kind === "sched" && i === 0))}
        ${g.moreFrames.length > 0
          ? html`<button
                type="button"
                class="d9-frame-toggle"
                @click=${() => toggleGroup(key)}
              >
                ${expanded ? "▼ collapse" : `▶ ${g.moreFrames.length} more frames`}
              </button>
              ${expanded ? g.moreFrames.map((f) => frameRow(f, false, true)) : nothing}`
          : nothing}
      </div>
    `;
  }

  function frameRow(f: FrameLine, leaf: boolean, deep = false): TemplateResult {
    const cls = classMap({ "d9-frame": true, leaf, deep });
    const text =
      f.docsUrl !== null
        ? html`<a href=${f.docsUrl} target="_blank" rel="noreferrer">${f.text}</a>`
        : f.text;
    return html`<div class=${cls}>${text}</div>`;
  }

  // ── Event tab ─────────────────────────────────────────────────────────────

  function relatedUiState(): RelatedUiState {
    const view = state().view;
    return {
      collapsed: view.relatedCollapsed,
      expand: view.relatedExpand,
      correlate: view.relatedCorrelate,
    };
  }

  function eventTemplate(sel: SelectionSlice): TemplateResult {
    const pinned = sel.pinnedEvent;
    if (pinned === null) {
      return html`<p class="d9-inspector-hint">
        Click a custom-event marker to see its fields here.
      </p>`;
    }
    const { fmtTs } = formatters();
    const view = buildEventDetail(pinned, data().customEvents, fmtTs);
    const eventName = pinned.detailEvent?.name ?? pinned.name;
    return html`
      <div class="d9-event-detail">
        ${pinned.events.length > 1 ? keyed(pinned.events, clusterTemplate(pinned, fmtTs)) : nothing}
        <div class="d9-event-title">${view.title}</div>
        ${view.rows.map((row) => eventRow(row, eventName))}
      </div>
    `;
  }

  function clusterTemplate(
    pinned: NonNullable<SelectionSlice["pinnedEvent"]>,
    fmtTs: (ns: number) => string,
  ): TemplateResult {
    const page = eventClusterPage(pinned);
    return html`
      <section class="d9-event-cluster" aria-label="Cluster events">
        <div class="d9-event-cluster-heading">
          <strong>${pinned.events.length} events</strong>
          <span>${page.start + 1}–${page.start + page.events.length}</span>
        </div>
        <div class="d9-event-cluster-list" tabindex="0" aria-label="Events in this cluster">
          ${repeat(page.events, (_, index) => page.start + index, (event, index) => html`
            <button
              type="button"
              class="d9-event-cluster-member"
              aria-pressed=${pinned.detailEvent === event ? "true" : "false"}
              @click=${() => selectMember(page.start + index)}
            >
              <span>${event.name}</span><time>${fmtTs(event.timestamp)}</time>
            </button>
          `)}
        </div>
        ${page.pages > 1 ? html`
          <nav class="d9-event-cluster-pages" aria-label="Cluster event pages">
            <button type="button" class="d9-event-btn" ?disabled=${page.page === 0}
              @click=${() => changeClusterPage(page.page - 1)}>Previous</button>
            <span>Page ${page.page + 1} of ${page.pages}</span>
            <button type="button" class="d9-event-btn" ?disabled=${page.page === page.pages - 1}
              @click=${() => changeClusterPage(page.page + 1)}>Next</button>
          </nav>
        ` : nothing}
      </section>
    `;
  }

  function selectMember(index: number): void {
    const pinned = state().selection.pinnedEvent;
    if (pinned === null) return;
    const lanes = data().laneData;
    store.update("selection", {
      pinnedEvent: selectClusterMember(pinned, index, lanes?.workerSpans ?? {}, lanes?.workerIds ?? []),
      selectedTaskId: null,
      pollDetail: null,
      spanFocus: null,
      focusedSpanId: null,
      taskDump: null,
    });
  }

  function changeClusterPage(page: number): void {
    const pinned = state().selection.pinnedEvent;
    if (pinned === null) return;
    store.update("selection", { pinnedEvent: { ...pinned, clusterPage: page } });
    const list = host.querySelector(".d9-event-cluster-list");
    if (list !== null) list.scrollTop = 0;
  }

  function eventRow(
    row: ReturnType<typeof buildEventDetail>["rows"][number],
    eventName: string,
  ): TemplateResult {
    const { key, value, corrVal, chart } = row;
    return html`<div class="d9-kv-row d9-event-row">
      <span class="k">${key}</span><span class="v">${value}</span>
      ${corrVal !== null
        ? html`<button
            type="button"
            class="d9-kv-corr"
            title="Find events with ${key}=${corrVal}"
            aria-label="Correlate ${key}"
            @click=${() => correlate(key, corrVal)}
          >
            ↔
          </button>`
        : nothing}
      ${chart
        ? html`<button
            type="button"
            class="d9-kv-chart"
            title="Chart numeric field"
            aria-label="Chart ${key}"
            @click=${() => deps.chartField(eventName, key)}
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
          </button>`
        : nothing}
      <button
        type="button"
        class="d9-kv-copy"
        title="Copy value"
        aria-label="Copy ${key}"
        @click=${(e: MouseEvent) => copyValue(e, value)}
      >
        ⎘
      </button>
    </div>`;
  }

  // ── Related tab ────────────────────────────────────────────────────────────

  function relatedTemplate(sel: SelectionSlice): TemplateResult {
    const ev = sel.pinnedEvent?.detailEvent ?? null;
    if (ev === null) {
      return html`<p class="d9-inspector-hint">
        Select a single custom event to see related events, spans, and tasks.
      </p>`;
    }
    const d = data();
    const { fmtTs, fmtDelta } = formatters();
    const view = buildRelated(
      ev,
      {
        allEvents: d.customEvents,
        allSpans: d.laneData?.allSpans ?? [],
        columnarSpans: d.laneData?.columnarSpans,
        taskOf: taskResolver(),
        fmtTs,
        fmtDelta,
      },
      relatedUiState(),
    );
    return html`<div class="d9-related">${view.sections.map(relatedSection)}</div>`;
  }

  function relatedSection(sec: RelatedSection): TemplateResult {
    return html`
      <div class="d9-related-section">
        <button
          type="button"
          class="d9-related-head"
          aria-expanded=${sec.collapsed ? "false" : "true"}
          @click=${() => toggleSection(sec.title, !sec.collapsed)}
        >
          ${sec.collapsed ? "▶" : "▼"} ${sec.title}${sec.count != null ? ` (${sec.count})` : ""}
        </button>
        ${sec.collapsed
          ? nothing
          : html`<div class="d9-related-body">
              ${sec.empty !== null
                ? html`<div class="d9-related-empty">${sec.empty}</div>`
                : nothing}
              ${sec.loadBefore
                ? loadMoreRow(sec.title, "before", sec.loadBefore.count, sec.loadBefore.hidden)
                : nothing}
              ${sec.rows.map(relatedRow)}
              ${sec.loadAfter
                ? loadMoreRow(sec.title, "after", sec.loadAfter.count, sec.loadAfter.hidden)
                : nothing}
            </div>`}
      </div>
    `;
  }

  function relatedRow(row: RelatedRow): TemplateResult {
    const cls = classMap({ "d9-related-row": true, "r-self": row.self });
    if (row.self || row.target === null) {
      return html`<div class=${cls} style="padding-left:${row.padPx}px">
        <span class="r-name">${row.name}</span><span class="r-aside">${row.aside}</span>
      </div>`;
    }
    const target = row.target;
    return html`<div
      class=${cls}
      role="button"
      tabindex="0"
      style="padding-left:${row.padPx}px"
      @click=${() => navigateRelated(target)}
      @keydown=${(e: KeyboardEvent) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          navigateRelated(target);
        }
      }}
    >
      <span class="r-name">${row.name}</span><span class="r-aside">${row.aside}</span>
    </div>`;
  }

  function loadMoreRow(
    title: string,
    dir: "before" | "after",
    count: number,
    hidden: number,
  ): TemplateResult {
    const arrow = dir === "before" ? "↑" : "↓";
    const word = dir === "before" ? "earlier" : "later";
    return html`<button
      type="button"
      class="d9-related-loadmore"
      @click=${() => loadMore(title, dir)}
    >
      ${arrow} load ${count} more ${word} (${hidden} hidden)
    </button>`;
  }

  // ── Stack tab (task dumps + spawned tasks + region analysis) ─────────────

  function stackTemplate(sel: SelectionSlice): TemplateResult {
    if (sel.taskDump !== null) {
      const dumps = resolveTaskDumpCaptures(state().trace.trace, sel.taskDump);
      const count = dumps.length;
      if (count === 0) {
        return html`<p class="d9-inspector-hint">
          The selected task-dump captures are not present in the current trace.
        </p>`;
      }
      return html`
        <div class="d9-task-dump">
          <div class="d9-spawned-head">
            Waiting on — ${count} async stack capture${count === 1 ? "" : "s"}
          </div>
          <div class="d9-task-dump-fg-host" data-task-dump-fg-host></div>
        </div>
      `;
    }
    if (sel.spawnedTasksRange !== null) {
      const range = sel.spawnedTasksRange;
      const runtimeName = sel.spawnedTasksRuntime ?? null;
      const result = computeSpawnedTasks(data().queueData, range, runtimeName);
      const rangeLabel = formatHumanDuration(range.endNs - range.startNs);
      const view = buildSpawnedTasksView(result, rangeLabel);
      if (view === null) {
        return html`<p class="d9-inspector-hint">
          No tasks were first polled in the selected ${rangeLabel} range.
        </p>`;
      }
      return html`
        <div class="d9-spawned">
          <div class="d9-spawned-head">
            ${view.total} task${view.total > 1 ? "s" : ""} spawned
            ${view.runtimeName === null ? "" : html` on ${view.runtimeName}`}
            in ${view.rangeLabel}
          </div>
          ${view.groups.map(
            (g) => html`
              <div class="d9-spawned-group">
                <div class="d9-spawned-loc">${g.loc}</div>
                <div class="d9-spawned-tasks">
                  ${g.head.map(
                    (t) => html`<button
                      type="button"
                      class="d9-task-link"
                      @click=${() => selectTask(t.taskId)}
                    >
                      ${t.hex}
                    </button>`,
                  )}
                  ${g.moreCount > 0
                    ? html`<span class="d9-spawned-more">+${g.moreCount} more</span>`
                    : nothing}
                </div>
              </div>
            `,
          )}
        </div>
      `;
    }
    if (sel.sidebarRange !== null) {
      // Region select -> flamegraph / blocking-calls / heap. This is a
      // binding-free host: the region panel renders its interior (sub-tabs +
      // the embedded flamegraph widget) into it imperatively via
      // deps.regionPanel.sync(), so the inspector's re-renders never clobber
      // the canvas.
      return html`<div class="d9-region-host" data-region-host></div>`;
    }
    return html`<p class="d9-inspector-hint">
      Drag-select on the queue track to list tasks spawned in a range, or
      Shift-drag the timeline for a region analysis.
    </p>`;
  }

  // ── Durable UI-state mutations ───────────────────────────────────────────

  function selectTab(tab: InspectorTab): void {
    if (tab === state().view.inspectorTab) return;
    store.update("view", { inspectorTab: tab });
  }

  function toggleGroup(key: string): void {
    const next = new Set(state().view.expandedPollGroups);
    if (next.has(key)) next.delete(key);
    else next.add(key);
    store.update("view", { expandedPollGroups: next });
  }

  function toggleSection(title: string, collapsed: boolean): void {
    store.update("view", {
      relatedCollapsed: { ...state().view.relatedCollapsed, [title]: collapsed },
    });
  }

  function loadMore(title: string, dir: "before" | "after"): void {
    const cur: RelatedExpandState = state().view.relatedExpand[title] ?? { before: 0, after: 0 };
    const next: RelatedExpandState =
      dir === "before"
        ? { before: cur.before + 25, after: cur.after }
        : { before: cur.before, after: cur.after + 25 };
    store.update("view", {
      relatedExpand: { ...state().view.relatedExpand, [title]: next },
    });
  }

  function correlate(key: string, val: string): void {
    store.update("view", {
      relatedCorrelate: { key, val },
      inspectorTab: "related",
    });
  }

  // ── Store-dispatch seams (navigation + task links) ───────────────────────

  function navigateRelated(target: RelatedRow["target"]): void {
    if (target === null) return;
    if (target.kind === "span") {
      // Focus the span + center it. Centering the viewport is the interaction
      // layer's job; the inspector dispatches the focus, which the lanes
      // consume. Center via the span's midpoint.
      const ld = data().laneData;
      const span = ld?.spanByIdSingle.get(target.spanId) ?? null;
      store.update("selection", {
        focusedSpanId: target.spanId,
        spanFocus: { spanId: target.spanId, chain: new Set([target.spanId]) },
      });
      if (span !== null) centerViewOn((span.start + span.end) / 2);
      return;
    }
    // Event row: pin + center + mark the event.
    const ev = target.event;
    const taskId = taskResolver()(ev);
    store.update("selection", {
      pinnedEvent: {
        events: [ev],
        timestamp: ev.timestamp,
        taskId,
        name: ev.name,
        poll: null,
        detailEvent: ev,
      },
      selectedTaskId: null,
      pollDetail: null,
      taskDump: null,
    });
    centerViewOn(ev.timestamp);
  }

  /** Center the viewport on `ns`, keeping the current zoom. */
  function centerViewOn(ns: number): void {
    const vp = state().viewport;
    const span = vp.viewEnd - vp.viewStart;
    if (span <= 0) return;
    let start = ns - span / 2;
    let end = ns + span / 2;
    if (start < vp.minTs) {
      start = vp.minTs;
      end = start + span;
    }
    if (end > vp.maxTs) {
      end = vp.maxTs;
      start = end - span;
    }
    store.update("viewport", { viewStart: Math.max(vp.minTs, start), viewEnd: Math.min(vp.maxTs, end) });
  }

  function selectTask(taskId: number): void {
    // A spawned-task link selects the task (re-scopes to the Task tab).
    store.update("selection", {
      selectedTaskId: taskId,
      spanFocus: null,
      focusedSpanId: null,
      pinnedEvent: null,
      pollDetail: null,
      taskDump: null,
    });
  }

  function clearSelection(): void {
    // Explicit clear affordance - reset the inspector to its resting state.
    // DESELECT_PATCH drops the "All from spawn" pin too (#938).
    store.update("selection", {
      ...DESELECT_PATCH,
      sidebarRange: null,
      highlight: null,
      spawnedTasksRange: null,
      spawnedTasksRuntime: null,
      hoveredWakerTaskId: null,
    });
  }

  // ── Resize drag + width persistence ──────────────────────────────────────

  function applyWidth(width: number, persist: boolean): void {
    const clamped = clampWidth(width);
    // Apply to the DOM synchronously so the track column (flex sibling)
    // reflows to the new width THIS frame, before the tracks redraw below.
    host.style.width = `${clamped}px`;
    if (clamped !== state().uiPrefs.sidebarWidth) {
      store.update("uiPrefs", { sidebarWidth: clamped });
      // Poke the viewport channel so the track-CONTENT controllers redraw at
      // the new column width in real time: lanes/spans/cpu/... subscribe to
      // `viewport`, not `uiPrefs`, so a bare sidebarWidth change re-renders the
      // shell chrome + resizes the canvases but leaves their pixels stale.
      store.update("viewport", {});
    }
    if (persist) writeStoredWidth(clamped);
  }

  let dragging = false;
  function onResizeDown(e: MouseEvent): void {
    e.preventDefault();
    dragging = true;
    userResized = true;
    document.body.style.userSelect = "none";
    document.body.style.cursor = "col-resize";
    window.addEventListener("mousemove", onResizeMove);
    window.addEventListener("mouseup", onResizeUp);
  }
  function onResizeMove(e: MouseEvent): void {
    if (!dragging) return;
    // The inspector is on the right; dragging its left handle sets the width
    // from the pointer to the aside's right edge.
    const right = host.getBoundingClientRect().right;
    applyWidth(right - e.clientX, false);
  }
  function onResizeUp(): void {
    if (!dragging) return;
    dragging = false;
    document.body.style.userSelect = "";
    document.body.style.cursor = "";
    window.removeEventListener("mousemove", onResizeMove);
    window.removeEventListener("mouseup", onResizeUp);
    // Persist the final width: survives reload.
    writeStoredWidth(state().uiPrefs.sidebarWidth);
  }

  // ── Store subscription + esc registration ────────────────────────────────

  // Frame re-render on the content slices; readout-only re-render on the
  // high-frequency transient channel (so a hover never re-runs the tab
  // derivations - the split above).
  const unsubFrame = store.subscribe(
    ["trace", "selection", "uiPrefs", "view"],
    () => renderFrame(),
  );
  const unsubReadout = store.subscribe(["transient"], () => renderReadout());

  // Esc: the inspector's content selection (poll/event/range) is an escapable
  // surface at the `sidebar` priority band - Esc clears it before the entry's
  // fallback clears the task selection.
  const unregisterEsc = deps.esc.register({
    name: "inspector-selection",
    priority: ESC_PRIORITY.sidebar,
    isOpen: () => {
      const sel = state().selection;
      return (
        sel.pollDetail !== null ||
        sel.taskDump !== null ||
        sel.pinnedEvent !== null ||
        sel.sidebarRange !== null ||
        // The issues-rail jump marker: no sidebar behind it, but it is a
        // visible mark, so Esc must be able to take it back off the lanes.
        sel.highlight !== null ||
        sel.spawnedTasksRange !== null
      );
    },
    close: () => {
      const sel = state().selection;
      store.update("selection", {
        pinnedEvent: null,
        pollDetail: null,
        taskDump: null,
        sidebarRange: null,
        highlight: null,
        spawnedTasksRange: null,
        spawnedTasksRuntime: null,
        ...inspectorEscapePinPatch(sel),
      });
    },
  });

  // Initial paint so the aside is populated before the first store tick.
  renderFrame();

  return {
    dispose(): void {
      unsubFrame();
      unsubReadout();
      unregisterEsc();
      pollFg.destroy();
      taskDumpFg.destroy();
      taskFg.destroy();
      window.removeEventListener("mousemove", onResizeMove);
      window.removeEventListener("mouseup", onResizeUp);
    },
  };
}

// ── Width persistence helpers ───────────────────────────────────────────────

function clampWidth(width: number): number {
  const maxW =
    typeof window !== "undefined" ? window.innerWidth * MAX_WIDTH_VW : Infinity;
  return Math.round(Math.max(MIN_WIDTH, Math.min(maxW, width)));
}

/** Read the persisted inspector width; null when absent/unavailable. */
function readStoredWidth(): number | null {
  try {
    const raw = window.localStorage?.getItem(WIDTH_KEY);
    if (raw === null || raw === undefined) return null;
    const n = Number(raw);
    return Number.isFinite(n) && n >= MIN_WIDTH ? n : null;
  } catch {
    // localStorage can throw (private mode / disabled). One-time read on mount,
    // not a loop; degrade to the default width silently.
    return null;
  }
}

function writeStoredWidth(width: number): void {
  try {
    window.localStorage?.setItem(WIDTH_KEY, String(width));
  } catch {
    // Persistence unavailable (private mode): the width still applies in-store
    // for this session, it just will not survive reload. One-time per drag-end.
  }
}
