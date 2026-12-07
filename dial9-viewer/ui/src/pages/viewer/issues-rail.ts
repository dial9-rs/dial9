// The issues rail: a ranked, keyboard-navigable, sortable list of points of
// interest. A store-wired controller (createIssuesRail) created once so its
// sort memo lives across renders; it exposes a lit-html `template(state)` and
// `n`/`p` key bindings. Every handler dispatches store actions only - it never
// renders; the shell's store subscription repaints.
//
// The rail reads the derived POI model (poi.ts). Row click and `n`/`p` center
// the viewport on the POI and select its task; the filter dropdown and
// column-header sort re-scope/re-order the SAME detector rows, so the count is
// unchanged.

import { html, nothing, type TemplateResult } from "lit-html";
import { classMap } from "lit-html/directives/class-map.js";
import { ref } from "lit-html/directives/ref.js";
import type { ViewerStore } from "../../store/store.js";
import type { StoreState } from "../../types/state.js";
import type { IssueColKey, PoiSortKey, RailTab, TaskSortKey } from "../../types/state.js";
import type { PointOfInterest, PointOfInterestType } from "../../types/trace.js";
import type { KeyBinding } from "../../lib/interact/keyboard.js";
import { deriveLaneData } from "../../components/canvas/lanes/index.js";
import { spawnLocLabel } from "./task-detail-model.js";
import {
  POI_FILTERS,
  POI_WORST_N_CHOICES,
  SPAWN_DELAY_THRESHOLD_MAX_US,
  SPAWN_DELAY_THRESHOLD_MIN_US,
  derivePoiViewModel,
  filterLabel,
  parsePoiFilter,
  parsePoiWorstN,
  parseSpawnThresholdUs,
  poiAnchor,
  poiIndexForAnchor,
  poiJump,
  stepIndex,
  worstNLabel,
  type PoiViewModel,
} from "./poi.js";
import {
  deriveTaskViewModel,
  type TaskIndexRow,
  type TaskViewModel,
} from "./tasks-model.js";

/** A sortable column: its state key, header label, and default direction. */
interface Column {
  key: PoiSortKey;
  label: string;
  /** Column-scoped tooltip. */
  title: string;
  /** Direction applied on the FIRST click of this column. */
  defaultDir: "asc" | "desc";
}

const COLUMNS: readonly Column[] = [
  { key: "worker", label: "worker", title: "Sort by worker thread", defaultDir: "asc" },
  { key: "kind", label: "what", title: "Sort by issue kind", defaultDir: "asc" },
  { key: "time", label: "t", title: "Sort by time (chronological)", defaultDir: "asc" },
  { key: "duration", label: "dur", title: "Sort by severity (worst first)", defaultDir: "desc" },
];

/** A sortable Tasks-tab column. */
interface TaskColumn {
  key: TaskSortKey;
  label: string;
  title: string;
  defaultDir: "asc" | "desc";
}

const TASK_COLUMNS: readonly TaskColumn[] = [
  { key: "id", label: "task", title: "Sort by task id", defaultDir: "asc" },
  { key: "loc", label: "spawn", title: "Sort by spawn location", defaultDir: "asc" },
  { key: "polls", label: "polls", title: "Sort by poll count", defaultDir: "desc" },
  { key: "total", label: "total", title: "Sort by total poll time", defaultDir: "desc" },
  { key: "longest", label: "longest", title: "Sort by longest poll", defaultDir: "desc" },
  { key: "lifetime", label: "life", title: "Sort by lifetime", defaultDir: "desc" },
];

/** Clamp bounds for the rail's resize drag: never narrower than a usable
 *  table, never wider than 60% of the viewport (the track column must stay
 *  workable). */
const MIN_RAIL_WIDTH = 220;
const MAX_RAIL_VW = 0.6;

/**
 * Clamp a dragged rail width to [MIN_RAIL_WIDTH, MAX_RAIL_VW * viewport],
 * rounded to whole px. Exported for the bounds test; the drag handler calls
 * it with the live window.innerWidth.
 */
export function clampRailWidth(width: number, viewportWidth: number): number {
  const maxW = Number.isFinite(viewportWidth)
    ? viewportWidth * MAX_RAIL_VW
    : Infinity;
  return Math.round(Math.max(MIN_RAIL_WIDTH, Math.min(maxW, width)));
}

/** Absolute column floor, used when the header measurement is degenerate
 *  (missing button, zero-width text). */
const MIN_COL_WIDTH = 24;

/**
 * Clamp a dragged rail-table column width, rounded to whole px.
 *
 * The floor is the column HEADER's measured content width (passed by the
 * drag handler), so shrinking stops where the label would start to clip;
 * never below MIN_COL_WIDTH. No upper bound - the table scrolls horizontally
 * inside the rail. Exported for the bounds test.
 */
export function clampColWidth(width: number, headerMinWidth: number): number {
  const floor = Math.max(
    MIN_COL_WIDTH,
    Number.isFinite(headerMinWidth) ? headerMinWidth : 0,
  );
  return Math.round(Math.max(floor, width));
}

/** The per-column widths maps the two rail tables render from (uiPrefs). */
type TaskColWidths = StoreState["uiPrefs"]["taskColWidths"];
type IssueColWidths = StoreState["uiPrefs"]["issueColWidths"];

/** The Issues table's th order: the severity dot, then the sortable four.
 *  Must match railTable's header markup - the seeding pairs these keys with
 *  `thead th` by index. */
const ISSUE_COL_KEYS: readonly IssueColKey[] = ["dot", ...COLUMNS.map((c) => c.key)];

/** The header-divider drag handlers for one rail table. */
interface ColResizeHandlers<K extends string> {
  /** Mousedown on column `key`'s divider: begin the drag. */
  onDown(e: MouseEvent, key: K): void;
  /** Double-click on any divider: back to automatic content-fit layout. */
  resetAll(): void;
  /** Detach mid-drag listeners + forced cursor (dispose safety). */
  cancel(): void;
}

/** The header label's rendered width (text + button padding): the shrink
 *  floor, so a drag can never clip the label. Measured with a Range - the
 *  button itself is width:100%, so its own box tells nothing. */
function headerContentWidth(th: HTMLElement): number {
  const button = th.querySelector<HTMLElement>(".d9-rail-sort");
  if (button === null) return 0;
  const range = th.ownerDocument.createRange();
  range.selectNodeContents(button);
  const text = range.getBoundingClientRect().width;
  const style = th.ownerDocument.defaultView?.getComputedStyle(button);
  const pad = style
    ? parseFloat(style.paddingLeft) + parseFloat(style.paddingRight)
    : 0;
  return Math.ceil(text + pad);
}

/**
 * The per-column drag mechanics for one rail table, writing through the
 * injected accessors so each instance owns exactly one uiPrefs map. `keys`
 * lists the table's columns in `thead th` DOM order (including non-draggable
 * ones like the severity dot), which the first-drag seeding pairs by index.
 */
function createColResize<K extends string>(
  keys: readonly K[],
  get: () => Readonly<Partial<Record<K, number>>>,
  set: (widths: Partial<Record<K, number>>) => void,
): ColResizeHandlers<K> {
  let dragKey: K | null = null;
  let startX = 0;
  let startWidth = 0;
  let minWidth = MIN_COL_WIDTH;

  function onDown(e: MouseEvent, key: K): void {
    const th = (e.currentTarget as HTMLElement).closest("th");
    const table = th?.closest("table");
    if (th == null || table == null) return;
    e.preventDefault();
    e.stopPropagation();
    // First drag: seed EVERY column from its exact rendered width, so
    // switching to fixed layout changes only the dragged column - the table
    // does not shift at all until the pointer moves.
    let widths = get();
    if (Object.keys(widths).length === 0) {
      const seeded: Partial<Record<K, number>> = {};
      const ths = table.querySelectorAll("thead th");
      keys.forEach((colKey, i) => {
        const header = ths[i];
        if (header !== undefined) {
          seeded[colKey] = Math.round(header.getBoundingClientRect().width);
        }
      });
      set(seeded);
      widths = get();
    }
    dragKey = key;
    startX = e.clientX;
    startWidth = widths[key] ?? Math.round(th.getBoundingClientRect().width);
    minWidth = headerContentWidth(th);
    document.body.style.userSelect = "none";
    document.body.style.cursor = "col-resize";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  }
  function onMove(e: MouseEvent): void {
    if (dragKey === null) return;
    const width = clampColWidth(startWidth + (e.clientX - startX), minWidth);
    const cur = get();
    if (cur[dragKey] !== width) {
      set({ ...cur, [dragKey]: width });
    }
  }
  function onUp(): void {
    if (dragKey === null) return;
    dragKey = null;
    document.body.style.userSelect = "";
    document.body.style.cursor = "";
    window.removeEventListener("mousemove", onMove);
    window.removeEventListener("mouseup", onUp);
  }

  return {
    onDown,
    resetAll(): void {
      set({});
    },
    cancel: onUp,
  };
}

/** The fixed-layout bits a rail table renders once any column is pinned:
 *  the colgroup, and an explicit table width (= the pinned sum) so column
 *  widths hold exactly. A partial map (hand-edited URL) keeps table width at
 *  the CSS 100% so unspecified columns absorb the remainder. */
function fixedLayout(
  keys: readonly string[],
  colWidths: Readonly<Partial<Record<string, number>>>,
): { fixed: boolean; tableStyle: string; colgroup: TemplateResult | typeof nothing } {
  const widths = keys.map((key) => colWidths[key]);
  const fixed = widths.some((w) => w !== undefined);
  if (!fixed) return { fixed, tableStyle: "", colgroup: nothing };
  const complete = widths.every((w) => w !== undefined);
  const tableStyle = complete
    ? `width:${widths.reduce((sum, w) => (sum ?? 0) + (w ?? 0), 0)}px`
    : "";
  const colgroup = html`<colgroup>
    ${widths.map((w) =>
      w !== undefined ? html`<col style="width:${w}px" />` : html`<col />`,
    )}
  </colgroup>`;
  return { fixed, tableStyle, colgroup };
}

/** A lit `ref` callback. */
type RefCallback = (el: Element | undefined) => void;

/**
 * A ref callback that runs `act` on the first element it is given. Each
 * request installs a fresh one, which lit calls once that element renders and
 * never again on later repaints, so a pan never fights the user's own rail
 * scrolling. `act` runs after the render: lit calls a ref before a new
 * template's fragment (e.g. the issues table after a tab switch) is attached.
 */
function once(act: (el: Element) => void): RefCallback {
  let done = false;
  return (el) => {
    if (done || el === undefined) return;
    done = true;
    queueMicrotask(() => {
      if (el.isConnected) act(el);
    });
  };
}

const NOOP_REF: RefCallback = () => {};

/** Scroll a rail row into its list just far enough to clear the sticky header
 *  and the bottom edge; a row already in full view does not move. */
function revealRow(row: Element): void {
  const list = row.closest(".d9-rail-list");
  if (list === null) return;
  const view = list.getBoundingClientRect();
  const top = list.querySelector("thead th")?.getBoundingClientRect().bottom ?? view.top;
  const r = row.getBoundingClientRect();
  if (r.top < top) list.scrollTop -= top - r.top;
  else if (r.bottom > view.bottom) list.scrollTop += r.bottom - view.bottom;
}

export interface IssuesRailController {
  /** The rail template for one render pass (reads live store state). */
  template(state: StoreState): TemplateResult;
  /** `n`/`p` step bindings for the unified key router. */
  keyBindings: readonly KeyBinding[];
  /**
   * Supply the "scroll a worker's lane into view" action. Bound by the page
   * entry once the lanes are mounted, since those mount after the shell builds
   * this controller. Jumping to a POI calls it so the target lane is actually
   * visible, not merely time-aligned.
   */
  setRevealWorker(reveal: (workerId: number) => void): void;
  /** List one detector on the Issues tab (in the rail's current sort),
   *  scrolled to its top (the red-flags panel's "More in the issues rail").
   *  Like the filter control it drops the current issue row and its
   *  highlight; the view and the task/poll selection stay. */
  showInRail(filter: PointOfInterestType): void;
  /** List one detector and jump to one of its points (a toolbar red-flags
   *  occurrence), exactly as clicking its row does. Matched by its stable
   *  anchor, since the rail may hold a list of a different length; a point
   *  the rail does not hold is handled as `showInRail`. */
  jumpToOccurrence(filter: PointOfInterestType, poi: PointOfInterest): void;
  /** No live resources; present for symmetry with the track controllers. */
  dispose(): void;
}

/** Build the store-wired issues-rail controller. */
export function createIssuesRail(store: ViewerStore): IssuesRailController {
  // Sort memo: derivePoiViewModel re-sorts the retained list and formats the
  // visible window, so cache it and skip that work on a pan/zoom/selection
  // repaint (the common frame). `index` is part of the key because the
  // formatted window is anchored on it - stepping past the window edge has to
  // re-slice.
  //
  // INVARIANT: every `poi` field derivePoiViewModel reads must appear in the
  // key. One left out shows the previous list after the control that owns it
  // changes, which reads as the control being broken.
  let cacheKey = "";
  let cacheVm: PoiViewModel | null = null;

  function viewModel(state: StoreState): PoiViewModel {
    const trace = state.trace.trace;
    const { poi, viewport } = state;
    const key = trace
      ? `${idOf(trace)}|${poi.filter}|${poi.spawnThresholdUs}|${poi.worstN}|${poi.sortKey}|${poi.sortDir}|${viewport.minTs}|${poi.index}`
      : "none";
    if (cacheVm === null || key !== cacheKey) {
      cacheKey = key;
      cacheVm = derivePoiViewModel(trace, poi, viewport.minTs);
    }
    return cacheVm;
  }

  // Tasks-tab memo, keyed on its own sort state; the task index itself is
  // memoized on trace identity in tasks-model, so this only re-sorts + re-slices.
  let taskCacheKey = "";
  let taskCacheVm: TaskViewModel | null = null;

  function taskViewModel(state: StoreState): TaskViewModel {
    const trace = state.trace.trace;
    const { poi } = state;
    const pin = state.selection.scopedSpawnLoc;
    const selectedTaskId = state.selection.selectedTaskId;
    // The pin reshapes the list and the selection places the cursor in it, so
    // both belong in the key: without them the memo serves the previous
    // family, or the previous row highlighted.
    const key = trace
      ? `${idOf(trace)}|${poi.taskSort}|${poi.taskSortDir}|${poi.taskIndex}|${pin ?? ""}|${selectedTaskId ?? ""}`
      : "none";
    if (taskCacheVm === null || key !== taskCacheKey) {
      taskCacheKey = key;
      taskCacheVm = deriveTaskViewModel(trace, poi, pin, selectedTaskId);
    }
    return taskCacheVm;
  }

  /**
   * Bring a worker's lane row on screen. Bound late by the page entry: the
   * lanes are mounted after the shell (so their subscriber paints after the
   * chrome), which is after this controller is constructed. No-op until then,
   * and no-op in tests that never mount lanes.
   */
  let revealWorker: (workerId: number) => void = () => {};

  /** One-shot follow-ups for the next render: bring the selected row into
   *  the rail's scroll box, and reset the issues list to its top. */
  let onSelectedRowRender: RefCallback = NOOP_REF;
  let onListRender: RefCallback = NOOP_REF;
  const revealSelectedRow = (): void => {
    onSelectedRowRender = once(revealRow);
  };
  const scrollListToTop = (): void => {
    onListRender = once((list) => {
      list.scrollTop = 0;
    });
  };

  /** Switch the Issues tab to one detector. Like the filter control, this
   *  keeps the user's sort and drops the current issue. */
  function listDetector(filter: PointOfInterestType): void {
    setTab("issues");
    deselectIssue({ filter });
  }

  /** Center + select on the POI at absolute `index` of the retained list.
   *  Indexes `sorted`, not `rows`: `n`/`p` step the whole list while only a
   *  window around the cursor is ever formatted. */
  function jumpTo(index: number): void {
    const state = store.getState();
    const vm = viewModel(state);
    const poi = vm.sorted[index];
    if (poi === undefined) return;
    const jump = poiJump(poi, state.viewport);
    const taskId = poi.span.taskId;
    const pollDetail =
      state.trace.trace !== null && taskId !== undefined
        ? deriveLaneData(state.trace.trace).workerSpans[poi.worker]?.polls.find(
            (poll) => poll.start === poi.span.start && poll.taskId === taskId,
          ) ?? null
        : null;
    store.update("viewport", { viewStart: jump.viewStart, viewEnd: jump.viewEnd });
    store.update("selection", {
      selectedTaskId: jump.selectedTaskId,
      pollDetail,
      spanFocus: null,
      focusedSpanId: null,
      taskDump: null,
      // Always written, so the previous jump's box never outlives its row.
      highlight: jump.highlight,
    });
    store.update("poi", { index });
    // Moving the time window is not enough: the lanes box scrolls
    // independently, so a POI on a lane below the fold would leave the user
    // looking at an unchanged screen. Likewise the rail: a jump from `n`/`p`
    // or the toolbar can land on a row scrolled out of the list.
    revealWorker(poi.worker);
    revealSelectedRow();
  }

  /** Select a task and reveal it: frame its lifetime horizontally, scroll to
   *  its first-poll worker vertically. A task runs on many workers, so there is
   *  no single lane - the first poll's worker is the most defensible target. */
  function jumpToTask(index: number): void {
    const vm = taskViewModel(store.getState());
    const task = vm.sorted[index];
    if (task === undefined) return;
    const vp = store.getState().viewport;
    const window = revealTaskWindow(task, vp);
    if (window !== null) {
      store.update("viewport", { viewStart: window.start, viewEnd: window.end });
    }
    store.update("selection", {
      selectedTaskId: task.taskId,
      spanFocus: null,
      focusedSpanId: null,
      pinnedEvent: null,
      pollDetail: null,
      taskDump: null,
      highlight: null,
    });
    store.update("poi", { taskIndex: index });
    if (task.firstPollWorker >= 0) revealWorker(task.firstPollWorker);
    revealSelectedRow();
  }

  /**
   * Pin (or clear) the spawn location the task list is filtered to. The same
   * state the Task tab's scope switch writes, so the rail, the lanes and the
   * inspector cannot disagree about which family is in view.
   *
   * The cursor is not touched: it is derived from the selected task, so it
   * re-resolves against the new list on its own.
   */
  function pinSpawnLoc(location: string | null): void {
    if (store.getState().selection.scopedSpawnLoc === location) return;
    store.update("selection", { scopedSpawnLoc: location });
  }

  /** `n`/`p`: step the current tab's cursor and jump. Steps across the whole
   *  retained/sorted list, which is what the index addresses. */
  function step(dir: 1 | -1): boolean {
    const state = store.getState();
    if (state.poi.railTab === "tasks") {
      const vm = taskViewModel(state);
      const next = stepIndex(vm.total, vm.index, dir);
      if (next < 0) return false;
      jumpToTask(next);
      return true;
    }
    const vm = viewModel(state);
    const next = stepIndex(vm.retained, state.poi.index, dir);
    if (next < 0) return false; // nothing to step to - decline the key
    jumpTo(next);
    return true;
  }

  function setTab(railTab: RailTab): void {
    store.update("poi", { railTab });
  }

  /** Drop the current issue: every control that re-derives the list unselects,
   *  and the jump's highlight box has to go with the row it belonged to. */
  function deselectIssue(patch: Partial<StoreState["poi"]>): void {
    store.update("poi", { ...patch, index: -1 });
    if (store.getState().selection.highlight !== null) {
      store.update("selection", { highlight: null });
    }
  }

  function setFilter(filter: PointOfInterestType): void {
    // A new filter rebuilds the list; the current index no longer maps.
    deselectIssue({ filter });
  }

  /** Resizes the list, so the current index no longer maps. The detector is not
   *  re-run: every choice is a prefix of the same severity-ranked result. */
  function setWorstN(raw: string): void {
    const worstN = parsePoiWorstN(raw);
    if (worstN === null) return;
    if (worstN === store.getState().poi.worstN) return;
    deselectIssue({ worstN });
  }

  /** Rebuilds the list, so the current index is dropped. An unparseable value
   *  is ignored rather than snapping the rail back to the default mid-edit. */
  function setSpawnThreshold(raw: string): void {
    const spawnThresholdUs = parseSpawnThresholdUs(raw);
    if (spawnThresholdUs === null) return;
    if (spawnThresholdUs === store.getState().poi.spawnThresholdUs) return;
    deselectIssue({ spawnThresholdUs });
  }

  function sortTaskByColumn(col: TaskColumn): void {
    const { poi } = store.getState();
    const dir =
      poi.taskSort === col.key
        ? poi.taskSortDir === "asc"
          ? "desc"
          : "asc"
        : col.defaultDir;
    store.update("poi", { taskSort: col.key, taskSortDir: dir, taskIndex: -1 });
  }

  /** A column header click: toggle direction if already active, else its
   *  default direction. Index is preserved by re-clamping (a re-sort keeps
   *  the same rows), matching the "sort is count-independent" contract. */
  function sortByColumn(col: Column): void {
    const { poi } = store.getState();
    const dir =
      poi.sortKey === col.key
        ? poi.sortDir === "asc"
          ? "desc"
          : "asc"
        : col.defaultDir;
    deselectIssue({ sortKey: col.key, sortDir: dir });
  }

  // ── Resize drag (the rail's right-edge handle) ──────────────────────────
  // Width lives in uiPrefs.railWidth: the shell re-renders the rail (and
  // re-sizes the track canvases) on every uiPrefs change, and the trackPrefs
  // subscriber persists it. The imperative style write below only pre-empts
  // the store-driven render within the same frame so the drag never lags.

  let dragHost: HTMLElement | null = null;
  let dragLeft = 0;

  function applyWidth(width: number): void {
    const clamped = clampRailWidth(width, window.innerWidth);
    if (dragHost !== null) dragHost.style.width = `${clamped}px`;
    if (clamped !== store.getState().uiPrefs.railWidth) {
      store.update("uiPrefs", { railWidth: clamped });
      // Poke the viewport channel so the track-CONTENT controllers redraw at
      // the new column width in real time: lanes/spans/cpu/... subscribe to
      // `viewport`, not `uiPrefs`, so a bare railWidth change re-renders the
      // shell chrome + resizes the canvases but leaves their pixels stale.
      store.update("viewport", {});
    }
  }

  function onResizeDown(e: MouseEvent): void {
    const host = (e.currentTarget as HTMLElement).closest<HTMLElement>(".d9-rail");
    if (host === null) return;
    e.preventDefault();
    dragHost = host;
    dragLeft = host.getBoundingClientRect().left;
    document.body.style.userSelect = "none";
    document.body.style.cursor = "col-resize";
    window.addEventListener("mousemove", onResizeMove);
    window.addEventListener("mouseup", onResizeUp);
  }
  function onResizeMove(e: MouseEvent): void {
    if (dragHost === null) return;
    // The rail is on the left; dragging its right handle sets the width from
    // the aside's left edge to the pointer.
    applyWidth(e.clientX - dragLeft);
  }
  function onResizeUp(): void {
    if (dragHost === null) return;
    dragHost = null;
    document.body.style.userSelect = "";
    document.body.style.cursor = "";
    window.removeEventListener("mousemove", onResizeMove);
    window.removeEventListener("mouseup", onResizeUp);
  }

  // ── Per-column resize drag (both rail tables' header dividers) ──────────
  // Store-driven only (no imperative style write): nothing outside the rail
  // depends on column widths, and the store's RAF tick re-renders the table
  // in the same frame the imperative write would land in. One instance per
  // table, each writing its own uiPrefs map through the injected accessors.

  const taskCols = createColResize(
    TASK_COLUMNS.map((col) => col.key),
    () => store.getState().uiPrefs.taskColWidths,
    (taskColWidths) => store.update("uiPrefs", { taskColWidths }),
  );
  const issueCols = createColResize(
    ISSUE_COL_KEYS,
    () => store.getState().uiPrefs.issueColWidths,
    (issueColWidths) => store.update("uiPrefs", { issueColWidths }),
  );

  const keyBindings: readonly KeyBinding[] = [
    { key: "n", onKey: () => step(1) },
    { key: "p", onKey: () => step(-1) },
  ];

  return {
    template: (state) => {
      // Compute only the ACTIVE tab's view model. The inactive tab's body and
      // head are not rendered, so building its (whole-trace) model would be
      // pure waste on the load frame - the Tasks index in particular is a full
      // poll scan the Issues tab never shows. The inactive side gets a trivial
      // empty model (a literal, no derivation).
      const tab = state.poi.railTab;
      const poiVm =
        tab === "issues" ? viewModel(state) : derivePoiViewModel(null, state.poi, 0);
      const taskVm =
        tab === "tasks" ? taskViewModel(state) : deriveTaskViewModel(null, state.poi);
      return railTemplate(
        tab,
        poiVm,
        taskVm,
        state.uiPrefs.railWidth,
        state.uiPrefs.taskColWidths,
        state.uiPrefs.issueColWidths,
        {
          setTab,
          setFilter,
          setWorstN,
          setSpawnThreshold,
          sortByColumn,
          jumpTo,
          sortTaskByColumn,
          jumpToTask,
          pinSpawnLoc,
          onResizeDown,
          taskCols,
          issueCols,
          selectedRowRef: onSelectedRowRender,
          issueListRef: onListRender,
        },
      );
    },
    keyBindings,
    setRevealWorker(reveal: (workerId: number) => void): void {
      revealWorker = reveal;
    },
    showInRail(filter: PointOfInterestType): void {
      listDetector(filter);
      scrollListToTop();
    },
    jumpToOccurrence(filter: PointOfInterestType, target: PointOfInterest): void {
      listDetector(filter);
      const index = poiIndexForAnchor(viewModel(store.getState()).sorted, poiAnchor(target));
      if (index >= 0) jumpTo(index);
      else scrollListToTop();
    },
    dispose(): void {
      cacheVm = null;
      taskCacheVm = null;
      revealWorker = () => {};
      // A dispose mid-drag must not leave window listeners or the forced
      // cursor behind.
      onResizeUp();
      taskCols.cancel();
      issueCols.cancel();
    },
  };
}

/**
 * The viewport window to frame a task in: its [spawn, terminate] lifetime with
 * ~15% padding when both bounds are known, else a window around its first poll
 * at the current zoom, else null (nothing usable to frame). Clamped to the
 * trace extent.
 */
function revealTaskWindow(
  task: TaskIndexRow,
  vp: { minTs: number; maxTs: number; viewStart: number; viewEnd: number },
): { start: number; end: number } | null {
  const clamp = (start: number, end: number): { start: number; end: number } => ({
    start: Math.max(vp.minTs, start),
    end: Math.min(vp.maxTs, end),
  });
  if (task.spawnTs != null && task.terminateTs != null && task.terminateTs > task.spawnTs) {
    const pad = (task.terminateTs - task.spawnTs) * 0.15;
    return clamp(task.spawnTs - pad, task.terminateTs + pad);
  }
  // No lifetime: center the current window on the first poll, keeping zoom.
  if (task.firstPollStart >= 0) {
    const width = vp.viewEnd - vp.viewStart;
    if (width > 0) {
      return clamp(task.firstPollStart - width / 2, task.firstPollStart + width / 2);
    }
  }
  return null;
}

interface RailHandlers {
  setTab(tab: RailTab): void;
  setFilter(filter: PointOfInterestType): void;
  setWorstN(raw: string): void;
  setSpawnThreshold(raw: string): void;
  sortByColumn(col: Column): void;
  jumpTo(index: number): void;
  sortTaskByColumn(col: TaskColumn): void;
  jumpToTask(index: number): void;
  pinSpawnLoc(location: string | null): void;
  onResizeDown(e: MouseEvent): void;
  taskCols: ColResizeHandlers<TaskSortKey>;
  issueCols: ColResizeHandlers<IssueColKey>;
  /** Ref for the selected row of either table (see `once`). */
  selectedRowRef: RefCallback;
  /** Ref for the issues list's scroll box (see `once`). */
  issueListRef: RefCallback;
}

/** The tab strip switching Issues vs Tasks. */
function railTabs(active: RailTab, h: RailHandlers): TemplateResult {
  const tab = (id: RailTab, label: string): TemplateResult => html`<button
    type="button"
    role="tab"
    class=${classMap({ "d9-rail-tab": true, on: id === active })}
    aria-selected=${id === active ? "true" : "false"}
    @click=${() => h.setTab(id)}
  >
    ${label}
  </button>`;
  return html`<div class="d9-rail-tabs" role="tablist" aria-label="Rail view">
    ${tab("issues", "Issues")}${tab("tasks", "Tasks")}
  </div>`;
}

/** The rail's lit-html template for one render pass. */
function railTemplate(
  tab: RailTab,
  vm: PoiViewModel,
  taskVm: TaskViewModel,
  width: number,
  taskColWidths: TaskColWidths,
  issueColWidths: IssueColWidths,
  h: RailHandlers,
): TemplateResult {
  return html`
    <aside
      class="d9-rail"
      role="region"
      aria-label="Issues and tasks"
      style="width:${width}px"
    >
      ${railTabs(tab, h)}
      ${tab === "tasks" ? tasksHead(taskVm, h) : issuesHead(vm, h)}
      ${tab === "tasks"
        ? taskVm.total === 0
          ? taskVm.hasFullTaskCoverage
            ? html`<p class="d9-rail-empty">No tasks in this trace.</p>`
            : html`<p class="d9-rail-empty">
                No tasks recorded. This trace was built without
                <code>--cfg tokio_unstable</code>, so only tasks spawned
                through dial9's own helpers are tracked, and this trace has
                none.
              </p>`
          : taskTable(taskVm, taskColWidths, h)
        : vm.total === 0
          ? html`<p class="d9-rail-empty">No issues match this filter.</p>`
          : railTable(vm, issueColWidths, h)}
      <div
        class="d9-rail-resize"
        role="separator"
        aria-orientation="vertical"
        aria-label="Resize issues rail"
        title="Drag to resize; widen to read full spawn locations"
        @mousedown=${h.onResizeDown}
      ></div>
    </aside>
  `;
}

function issuesHead(vm: PoiViewModel, h: RailHandlers): TemplateResult {
  const positionLabel =
    vm.total === 0
      ? "None found"
      : `${vm.index >= 0 ? vm.index + 1 : 0}/${vm.total.toLocaleString()}`;
  // The detectors rank rather than threshold, so a list shorter than the match
  // count is the NORMAL case, not an overflow. The denominator is printed only
  // when it tells the reader something (vm.showTotal), because "worst 50 of
  // 56,125" otherwise reads as "found 56,125 problems".
  const showing = vm.retained < vm.total;
  return html`
    <div class="d9-rail-head">
      <div class="d9-rail-title">
        <span class="d9-rail-heading">ISSUES</span>
        <span class="d9-rail-pos" data-poi-position>${positionLabel}</span>
      </div>
      ${showing
        ? html`<div
            class="d9-rail-truncated"
            data-poi-truncated
            title=${vm.cappedAtCeiling
              ? `Too many to list: the worst ${vm.retained.toLocaleString()} of ${vm.total.toLocaleString()} are shown.`
              : `Ranked by severity: the worst ${vm.retained.toLocaleString()} are shown.`}
          >
            showing worst ${vm.retained.toLocaleString()}${vm.showTotal
              ? ` of ${vm.total.toLocaleString()}`
              : ""}
          </div>`
        : nothing}
      <div class="d9-rail-controls">
        <label class="d9-rail-filter-label">
          <span class="d9-sr-only">Point-of-interest kind</span>
          <select
            class="d9-rail-filter"
            data-poi-filter
            aria-label="Point-of-interest kind"
            title="Which kind of point to list, worst first"
            @change=${(e: Event) => {
              const filter = parsePoiFilter((e.target as HTMLSelectElement).value);
              if (filter !== null) h.setFilter(filter);
            }}
          >
            ${POI_FILTERS.map(
              (f) => html`<option value=${f} ?selected=${f === vm.filter}>
                ${filterLabel(f)}
              </option>`,
            )}
          </select>
        </label>
        ${worstNControl(vm, h)}
        ${vm.filter === "spawn-delay" ? spawnThresholdControl(vm, h) : nothing}
        <span class="d9-rail-hint" title="Step issues with the n / p keys"
          ><kbd>n</kbd>/<kbd>p</kbd> step</span
        >
      </div>
    </div>
  `;
}

/**
 * How many of the worst points to list. The detectors rank by severity, so this
 * resizes the answer rather than filtering it - and it never re-runs a detector,
 * because every choice is a prefix of the same ranked list.
 */
function worstNControl(vm: PoiViewModel, h: RailHandlers): TemplateResult {
  return html`
    <label class="d9-rail-worst-label">
      <span class="d9-sr-only">How many issues to list</span>
      <select
        class="d9-rail-worst"
        data-poi-worst
        aria-label="How many issues to list"
        title="How many of the worst issues to list"
        @change=${(e: Event) => h.setWorstN((e.target as HTMLSelectElement).value)}
      >
        ${POI_WORST_N_CHOICES.map(
          (n) => html`<option value=${n} ?selected=${n === vm.worstN}>
            ${worstNLabel(n)}
          </option>`,
        )}
      </select>
    </label>
  `;
}

/**
 * Rendered only while the spawn-delay filter is active; it is the only detector
 * that takes a floor at all, so the control would do nothing elsewhere.
 *
 * `change`, not `input`: each commit re-runs the detector over the whole trace.
 */
function spawnThresholdControl(vm: PoiViewModel, h: RailHandlers): TemplateResult {
  return html`
    <label class="d9-rail-threshold-label">
      <span class="d9-rail-threshold-unit">&gt;</span>
      <input
        class="d9-rail-threshold"
        data-poi-threshold
        type="number"
        inputmode="numeric"
        min=${SPAWN_DELAY_THRESHOLD_MIN_US}
        max=${SPAWN_DELAY_THRESHOLD_MAX_US}
        step="10"
        .value=${String(vm.spawnThresholdUs)}
        aria-label="Spawn-to-first-poll delay threshold, microseconds"
        title=${vm.hasSpawnTimes
          ? "Only list tasks whose first poll came this long after the spawn"
          : "This trace carries no task-spawn timestamps: record with task tracking enabled to use this detector"}
        ?disabled=${!vm.hasSpawnTimes}
        @change=${(e: Event) => h.setSpawnThreshold((e.target as HTMLInputElement).value)}
      />
      <span class="d9-rail-threshold-unit">us</span>
    </label>
  `;
}

function tasksHead(vm: TaskViewModel, h: RailHandlers): TemplateResult {
  const positionLabel =
    vm.total === 0
      ? vm.pin !== null
        ? "No tasks here"
        : "No tasks"
      : `${vm.index >= 0 ? vm.index + 1 : 0}/${vm.total.toLocaleString()}`;
  return html`
    <div class="d9-rail-head">
      <div class="d9-rail-title">
        <span class="d9-rail-heading">TASKS</span>
        <span class="d9-rail-pos" data-task-position>${positionLabel}</span>
      </div>
      <div class="d9-rail-controls">
        ${vm.pin !== null ? pinChip(vm.pin, h) : nothing}
        <span class="d9-rail-hint" title="Step tasks with the n / p keys"
          ><kbd>n</kbd>/<kbd>p</kbd> step</span
        >
      </div>
    </div>
  `;
}

/**
 * The active spawn-location filter, shown where the Issues tab shows its own
 * filter control. A short list with no visible reason for being short is the
 * failure mode this exists to prevent: the chip names the family and clears it.
 */
function pinChip(pin: string, h: RailHandlers): TemplateResult {
  return html`
    <span class="d9-rail-pin" title=${`Task list filtered to tasks spawned at ${pin}`}>
      <bdi class="d9-rail-pin-loc">${spawnLocLabel(pin)}</bdi>
      <button
        type="button"
        class="d9-rail-pin-clear"
        aria-label="Clear the spawn-location filter"
        title="Show all tasks again"
        @click=${() => h.pinSpawnLoc(null)}
      >
        x
      </button>
    </span>
  `;
}

function railTable(
  vm: PoiViewModel,
  colWidths: IssueColWidths,
  h: RailHandlers,
): TemplateResult {
  const layout = fixedLayout(ISSUE_COL_KEYS, colWidths);
  return html`
    <div class="d9-rail-list" ${ref(h.issueListRef)}>
      <table
        class=${classMap({ "d9-rail-table": true, "d9-cols-fixed": layout.fixed })}
        style=${layout.tableStyle}
        role="listbox"
        aria-label="Points of interest"
        aria-activedescendant=${vm.index >= 0 ? `d9-poi-${vm.index}` : ""}
      >
        ${layout.colgroup}
        <thead>
          <tr>
            <th scope="col" aria-hidden="true"></th>
            ${COLUMNS.map(
              (col) => html`<th scope="col">
                <button
                  type="button"
                  class=${classMap({
                    "d9-rail-sort": true,
                    on: vm.sortKey === col.key,
                  })}
                  title=${col.title}
                  aria-label=${col.title}
                  @click=${() => h.sortByColumn(col)}
                >
                  ${col.label}${vm.sortKey === col.key
                    ? html`<span aria-hidden="true"
                        >${vm.sortDir === "asc" ? " ^" : " v"}</span
                      >`
                    : ""}
                </button>
                <span
                  class="d9-col-resize"
                  role="separator"
                  aria-orientation="vertical"
                  aria-label="Resize ${col.label} column"
                  title="Drag to resize the ${col.label} column; double-click to reset all columns"
                  @mousedown=${(e: MouseEvent) => h.issueCols.onDown(e, col.key)}
                  @dblclick=${h.issueCols.resetAll}
                ></span>
              </th>`,
            )}
          </tr>
        </thead>
        <tbody>
          ${vm.rows.map((row, i) => {
            // Rows are a window into the retained list; every id / selection
            // check / jump target is the ABSOLUTE index, so navigation keeps
            // working when the window is not anchored at 0.
            const abs = vm.windowStart + i;
            return html`
              <tr
                id=${`d9-poi-${abs}`}
                class=${classMap({ "d9-rail-row": true, on: abs === vm.index })}
                role="option"
                aria-selected=${abs === vm.index ? "true" : "false"}
                title=${`${row.worker} · ${row.kind} · ${row.time} · ${row.duration}`}
                @click=${() => h.jumpTo(abs)}
                ${abs === vm.index ? ref(h.selectedRowRef) : nothing}
              >
                <td class="d9-rail-dot-cell">
                  <span
                    class=${classMap({
                      "d9-rail-dot": true,
                      [`sev-${row.severity}`]: true,
                    })}
                    aria-hidden="true"
                  ></span>
                </td>
                <td class="d9-rail-worker">${row.worker}</td>
                <td>${row.kind}</td>
                <td class="d9-rail-num">${row.time}</td>
                <td class="d9-rail-num">${row.duration}</td>
              </tr>
            `;
          })}
        </tbody>
      </table>
    </div>
  `;
}

/** Give the hovered cell a native title tooltip carrying its own text, but
 *  only when that text is actually clipped (scrollWidth > clientWidth). Empty
 *  otherwise, so cells that fully fit show nothing. Reads `textContent` so the
 *  tooltip is scoped to the hovered cell, never the whole row. */
function titleWhenClipped(e: Event): void {
  const el = e.currentTarget as HTMLElement;
  el.title = el.scrollWidth > el.clientWidth ? (el.textContent ?? "") : "";
}

function taskTable(
  vm: TaskViewModel,
  colWidths: TaskColWidths,
  h: RailHandlers,
): TemplateResult {
  const layout = fixedLayout(
    TASK_COLUMNS.map((col) => col.key),
    colWidths,
  );
  return html`
    <div class="d9-rail-list">
      <table
        class=${classMap({
          "d9-rail-table": true,
          "d9-task-table": true,
          "d9-cols-fixed": layout.fixed,
        })}
        style=${layout.tableStyle}
        role="listbox"
        aria-label="Tasks"
        aria-activedescendant=${vm.index >= 0 ? `d9-task-${vm.index}` : ""}
      >
        ${layout.colgroup}
        <thead>
          <tr>
            ${TASK_COLUMNS.map((col) => {
              // A "-" lifetime cell reads as "instant task" unless the header
              // says it went unrecorded.
              const coverage =
                col.key === "lifetime" ? vm.taskLifetimeCoverage : "all";
              const unrecorded = coverage === "none";
              // Availability comes from whether spawn events are present, so
              // this is about what reached the view, not what the trace holds.
              const title = unrecorded
                ? "No task lifetimes in view (task tracking off, or nothing spawned in the window)"
                : coverage === "partial"
                  ? "Task lifetimes were not captured for every task (untracked runtime, or spawned before the capture window)"
                  : col.title;
              return html`<th scope="col">
                <button
                  type="button"
                  class=${classMap({
                    "d9-rail-sort": true,
                    on: vm.sortKey === col.key,
                    "d9-col-unrecorded": unrecorded,
                  })}
                  title=${title}
                  aria-label=${title}
                  @click=${() => h.sortTaskByColumn(col)}
                >
                  ${col.label}${vm.sortKey === col.key
                    ? html`<span aria-hidden="true"
                        >${vm.sortDir === "asc" ? " ^" : " v"}</span
                      >`
                    : ""}
                </button>
                <span
                  class="d9-col-resize"
                  role="separator"
                  aria-orientation="vertical"
                  aria-label="Resize ${col.label} column"
                  title="Drag to resize the ${col.label} column; double-click to reset all columns"
                  @mousedown=${(e: MouseEvent) => h.taskCols.onDown(e, col.key)}
                  @dblclick=${h.taskCols.resetAll}
                ></span>
              </th>`;
            })}
          </tr>
        </thead>
        <tbody>
          ${vm.rows.map((row, i) => {
            const abs = vm.windowStart + i;
            return html`
              <tr
                id=${`d9-task-${abs}`}
                class=${classMap({ "d9-rail-row": true, on: abs === vm.index })}
                role="option"
                aria-selected=${abs === vm.index ? "true" : "false"}
                @click=${() => h.jumpToTask(abs)}
                ${abs === vm.index ? ref(h.selectedRowRef) : nothing}
              >
                <td class="d9-task-id" title="" @pointerenter=${titleWhenClipped}>${row.id}</td>
                <td class="d9-task-loc" title="" @pointerenter=${titleWhenClipped}>
                  <bdi>${row.loc}</bdi>
                  ${row.task.spawnLoc !== null && row.task.spawnLoc !== vm.pin
                    ? html`<button
                        type="button"
                        class="d9-task-loc-pin"
                        title="Show only tasks spawned here"
                        aria-label=${`Filter to tasks spawned at ${row.task.spawnLoc}`}
                        @click=${(e: Event) => {
                          // The row click selects; this must not also do that.
                          e.stopPropagation();
                          h.pinSpawnLoc(row.task.spawnLoc);
                        }}
                      >
                        pin
                      </button>`
                    : nothing}
                </td>
                <td class="d9-rail-num" title="" @pointerenter=${titleWhenClipped}>${row.polls}</td>
                <td class="d9-rail-num" title="" @pointerenter=${titleWhenClipped}>${row.total}</td>
                <td class="d9-rail-num" title="" @pointerenter=${titleWhenClipped}>${row.longest}</td>
                <td class="d9-rail-num" title="" @pointerenter=${titleWhenClipped}>${row.lifetime}</td>
              </tr>
            `;
          })}
        </tbody>
      </table>
    </div>
  `;
}

/** A stable per-trace identity string for the sort-memo key. */
let idSeq = 0;
const idMap = new WeakMap<object, number>();
function idOf(trace: object): number {
  let id = idMap.get(trace);
  if (id === undefined) {
    id = ++idSeq;
    idMap.set(trace, id);
  }
  return id;
}
