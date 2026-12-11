// Browse view component: status/warning chrome, host-label column, the
// density heatmap canvas, the time axis and the reset-zoom button. Density
// math comes from heatmap.js (accumulateDensity, tiling, gaps, boot
// transitions, densityColor ramp).
//
// The paint is memoized on its redraw triggers: a new result set (rows
// identity), a domain change (zoom/reset), a TZ flip, a resize, or a scroll
// (browse.renderEpoch). Other browse changes, such as the selection, re-run
// the cheap chrome writes only.

// Leaf heatmap seam, not the lib/canvas barrel (see actions.ts: the barrel
// evaluates trace_analysis.js, which the browser page must not carry).
import {
  accumulateDensity,
  bootTransitions,
  densityColor,
} from "../../lib/canvas/heatmap.js";
import { assertInScheduledRender } from "../../store/store.js";
import { ROW_H } from "./actions.js";
import type { PageCtx } from "./ctx.js";
import { timeToX } from "./format.js";
import { axisTicks, type AxisTick } from "./heatmap-axis.js";
import { contentFitLabelWidth } from "./heatmap-label-resize.js";
import type { HeatmapRow, TimeDomain } from "./state.js";
import { renderStatus } from "./status-render.js";

// Read the label-column width from the --heatmap-label-w CSS custom
// property so the JS axis layout and the CSS column width share a single
// source. Lazy so the stylesheet is applied first.
let labelW: number | null = null;
function LABEL_W(): number {
  if (labelW === null) {
    labelW =
      parseFloat(
        getComputedStyle(document.documentElement).getPropertyValue("--heatmap-label-w"),
      ) || 220;
  }
  return labelW;
}

// Precomputed 256-entry density color ramp. Building a color string per
// pixel column is the hot path; quantizing to 256 buckets lets us reuse
// strings (and, with run-length coalescing, collapse adjacent equal-color
// columns into a single fillRect).
let densityPalette: string[] | null = null;
function densityPaletteColor(norm: number): string {
  if (!densityPalette) {
    densityPalette = new Array<string>(256);
    for (let i = 0; i < 256; i++) densityPalette[i] = densityColor(i / 255);
  }
  const idx = norm >= 1 ? 255 : norm <= 0 ? 0 : (norm * 255) | 0;
  return densityPalette[idx]!;
}

export function mountBrowseView({ store, els, actions }: PageCtx): void {
  let lastRows: readonly HeatmapRow[] | null = null;
  let lastDomain: TimeDomain | null = null;
  let lastTz: boolean | null = null;
  let lastEpoch = -1;
  let lastHeight = -1;
  let densityRows: readonly HeatmapRow[] | null = null;
  let densityDomain: TimeDomain | null = null;
  let densityWidth = -1;
  let colMax = 0;
  let paintedRows: readonly HeatmapRow[] | null = null;
  let paintedDomain: TimeDomain | null = null;
  let paintedTz: boolean | null = null;
  let paintedWidth = -1;
  let paintedDpr = -1;
  let paintedViewportHeight = -1;
  let paintedOffsetLeft = -1;
  let paintedTop = 0;
  let paintedBottom = 0;

  els.heatmapShowAllHosts.addEventListener("click", () => actions.showAllHosts());
  els.heatmapHostFilter.addEventListener("input", () => actions.filterHosts(els.heatmapHostFilter.value));
  els.heatmapHostClear.addEventListener("click", () => actions.filterHosts(""));
  const repaint = () => store.update("browse", {
    renderEpoch: store.getState().browse.renderEpoch + 1,
  });
  els.heatmapBody.addEventListener("scroll", repaint);
  // Header/credential-panel changes can resize the viewport without a
  // window resize. Hidden tabs are measured again when they become visible.
  if (typeof ResizeObserver !== "undefined") {
    new ResizeObserver(repaint).observe(els.heatmapBody);
  }

  function hostButton(row: HeatmapRow): HTMLButtonElement {
    const button = document.createElement("button");
    button.type = "button";
    button.setAttribute("aria-label", `Focus on ${row.label}`);
    button.addEventListener("click", () => actions.focusHost(row));
    return button;
  }

  // The label window in the DOM: rows [labelFirst, labelEnd) of labelRows.
  // Only rows near the viewport are built, like the canvas strips, plus the
  // first and last hosts and a focused row, each built apart.
  let labelRows: readonly HeatmapRow[] | null = null;
  let labelFirst = 0;
  let labelEnd = 0;

  /** Rows [first, end) to build around the viewport, one viewport of overscan
   *  each side. */
  function labelWindow(rowCount: number): [number, number] {
    // A hidden or unmeasured body still builds a screenful.
    const viewport = els.heatmapBody.clientHeight || 40 * ROW_H;
    const scrollTop = els.heatmapBody.scrollTop;
    const first = Math.max(0, Math.floor((scrollTop - viewport) / ROW_H));
    const end = Math.min(rowCount, Math.ceil((scrollTop + 2 * viewport) / ROW_H));
    return [first, Math.max(first, end)];
  }

  /** Unknown-layout rows are plain text, with no control to focus. */
  const isHost = (row: HeatmapRow): boolean => row.segments[0]?.layout !== "unknown";

  /** The first and last rows with a host control, if any. */
  function hostBounds(rows: readonly HeatmapRow[]): [number, number] | null {
    let first = 0;
    while (first < rows.length && !isHost(rows[first]!)) first++;
    if (first === rows.length) return null;
    let last = rows.length - 1;
    while (!isHost(rows[last]!)) last--;
    return [first, last];
  }

  /** The row index of the label holding keyboard focus, if any. */
  function focusedLabelIndex(): number | null {
    const active = document.activeElement as Element | null;
    if (!active || !Array.from(els.heatmapLabels.children).includes(active)) return null;
    const row = active.getAttribute("data-row");
    return row === null ? null : Number(row);
  }

  /** Scroll the least that shows row `index`, as focusing a label does. */
  function scrollRowIntoView(index: number): void {
    const viewport = els.heatmapBody.clientHeight || 40 * ROW_H;
    const top = index * ROW_H;
    if (top < els.heatmapBody.scrollTop) {
      els.heatmapBody.scrollTop = top;
    } else if (top + ROW_H > els.heatmapBody.scrollTop + viewport) {
      els.heatmapBody.scrollTop = top + ROW_H - viewport;
    }
  }

  // Host labels (one row per service/host; boot count annotated).
  // Unknown-layout groups render their raw directory path instead of a
  // guessed "service / host" split.
  function labelElement(row: HeatmapRow): HTMLElement {
    const boots = bootTransitions(row.segments);
    const unknown = !isHost(row);
    const label = unknown ? document.createElement("div") : hostButton(row);
    label.className = "row";
    if (unknown) {
      // Raw display: `host` carries the group's raw directory path
      // (segments.ts unknownGroupPath); no service/host split exists.
      label.append(document.createTextNode(row.host));
    } else {
      const svc = document.createElement("span");
      svc.className = "svc";
      svc.textContent = row.service;
      label.append(svc, document.createTextNode(` / ${row.host}`));
    }
    if (boots.length) {
      label.append(document.createTextNode(" "));
      const boot = document.createElement("span");
      boot.className = "boot";
      boot.title = `boot id changes ${boots.length} time(s) in this window`;
      boot.textContent = `▏${boots.length + 1} boots`;
      label.append(boot);
    }
    // Unknown-layout rows: the groupByHost label is " / <path>"; the raw
    // path alone is the honest tooltip.
    label.title = unknown ? row.host : row.label;
    return label;
  }

  /** Build the label rows in [first, end), focusing row `focusIndex`. */
  function renderLabelWindow(
    rows: readonly HeatmapRow[],
    first: number,
    end: number,
    focusIndex: number | null,
  ): void {
    els.heatmapLabels.textContent = "";
    // Padding stands in for the unbuilt rows above; the minimum height keeps
    // the column, and its divider, as tall as every row.
    els.heatmapLabels.style.paddingTop = `${first * ROW_H}px`;
    els.heatmapLabels.style.minHeight = `${rows.length * ROW_H}px`;
    // Built rows carry the selection highlight from the start, as the
    // selection overlay re-applies it only when the store renders.
    const sel = store.getState().browse.selection?.rows;
    const build = (r: number): HTMLElement => {
      const label = labelElement(rows[r]!);
      label.setAttribute("data-row", String(r));
      // Stripes follow the row index, as only some rows are built.
      if (r % 2) label.classList.toggle("odd", true);
      if (sel && r >= sel[0] && r <= sel[1]) label.classList.toggle("sel", true);
      els.heatmapLabels.appendChild(label);
      return label;
    };
    // Rows built outside the window sit out of the flow, at their own offset.
    const buildApart = (r: number): HTMLElement => {
      const label = build(r);
      label.style.position = "absolute";
      label.style.top = `${r * ROW_H}px`;
      return label;
    };
    const outside = (r: number): boolean => r < first || r >= end;
    const focused = focusIndex !== null && focusIndex < rows.length ? focusIndex : null;
    // The first and last hosts are always built, first and last in the
    // column, so Tab into the column lands on them and Tab past them leaves
    // it, as when every row was built.
    const hosts = hostBounds(rows);
    const firstApart = hosts && outside(hosts[0]) ? hosts[0] : null;
    const lastApart = hosts && hosts[1] !== hosts[0] && outside(hosts[1]) ? hosts[1] : null;
    let focusLabel: HTMLElement | undefined;
    if (firstApart !== null) {
      const label = buildApart(firstApart);
      if (firstApart === focused) focusLabel = label;
    }
    for (let r = first; r < end; r++) {
      const label = build(r);
      if (r === focused) focusLabel = label;
    }
    // The clear above detached the Show all hosts button. While a host is
    // focused, put it back right below the last host's row.
    if (store.getState().browse.unfocusedRows && end === rows.length) {
      els.heatmapLabels.appendChild(els.heatmapShowAllHosts);
    }
    // A focused row outside the window stays built too, so scrolling it away
    // keeps keyboard focus on it. It is out of the Tab order, which would
    // reach it out of row order; Tab from it is handled below.
    if (focused !== null && !focusLabel && focused !== lastApart) {
      focusLabel = buildApart(focused);
      focusLabel.setAttribute("tabindex", "-1");
    }
    if (lastApart !== null) {
      const label = buildApart(lastApart);
      if (lastApart === focused) focusLabel = label;
    }
    labelRows = rows;
    labelFirst = first;
    labelEnd = end;
    focusLabel?.focus({ preventScroll: true });
  }

  /** Show row `index`, rebuild the window around it and focus it. */
  function focusRowInWindow(rows: readonly HeatmapRow[], index: number): void {
    scrollRowIntoView(index);
    const [first, end] = labelWindow(rows.length);
    renderLabelWindow(rows, first, end, index);
  }

  // The browser's Tab order holds only the built labels, so Tab and
  // Shift+Tab from a label move to the next host along here, building it if
  // need be, as when every row was built. Unknown-layout rows are skipped, as
  // the browser skips them. From the first or last host, Tab leaves the
  // column as usual: they are first and last in it.
  els.heatmapLabels.addEventListener("keydown", (event) => {
    const { key, shiftKey } = event as KeyboardEvent;
    const rows = labelRows;
    const index = focusedLabelIndex();
    if (key !== "Tab" || !rows || index === null) return;
    const step = shiftKey ? -1 : 1;
    let next = index + step;
    while (next >= 0 && next < rows.length && !isHost(rows[next]!)) next += step;
    if (next < 0 || next >= rows.length) return;
    event.preventDefault();
    focusRowInWindow(rows, next);
  });

  /** A new row set: build the labels around the top and fit the column to
   *  the widest label of every row, built or not. */
  function rebuildLabels(rows: readonly HeatmapRow[]): void {
    // A rebuild must not strand keyboard focus on a removed label or the
    // disappearing Show all hosts button.
    const focusedIndex = focusedLabelIndex();
    const focusRow = document.activeElement === els.heatmapShowAllHosts
      ? labelRows?.[0]
      : focusedIndex === null ? undefined : labelRows?.[focusedIndex];
    // Bring a focused row that is still listed into view, as focusing it did
    // when every row was built.
    const focusIndex = focusRow ? rows.indexOf(focusRow) : -1;
    // The body cannot scroll past its content, so the column takes the new
    // rows' height first (Show all hosts grows it from one row).
    els.heatmapLabels.style.minHeight = `${rows.length * ROW_H}px`;
    if (focusIndex >= 0) scrollRowIntoView(focusIndex);
    const [first, end] = labelWindow(rows.length);
    renderLabelWindow(rows, first, end, focusIndex >= 0 ? focusIndex : null);

    const firstLabel = els.heatmapLabels.querySelector<HTMLElement>(".row");
    const context = document.createElement("canvas").getContext("2d");
    if (!firstLabel || !context) return;
    context.font = getComputedStyle(firstLabel).font;
    const widths: number[] = [];
    for (const row of rows) {
      const unknown = row.segments[0]?.layout === "unknown";
      widths.push(context.measureText(unknown ? row.host : row.label).width);
    }
    if (store.getState().browse.unfocusedRows) {
      widths.push(context.measureText(els.heatmapShowAllHosts.textContent ?? "").width);
    }
    const width = contentFitLabelWidth(widths, els.heatmapBody.clientWidth);
    document.documentElement.style.setProperty("--heatmap-label-w", `${width}px`);
  }

  /** After a scroll or resize: rebuild the label window once the viewport
   *  leaves it, keeping focus on the focused row. */
  function followLabelWindow(rows: readonly HeatmapRow[]): void {
    const viewport = els.heatmapBody.clientHeight || 40 * ROW_H;
    const top = Math.floor(els.heatmapBody.scrollTop / ROW_H);
    const bottom = Math.min(rows.length, Math.ceil((els.heatmapBody.scrollTop + viewport) / ROW_H));
    if (rows === labelRows && top >= labelFirst && bottom <= labelEnd) return;
    const focusedIndex = focusedLabelIndex();
    const focusRow = focusedIndex === null ? undefined : labelRows?.[focusedIndex];
    const focusIndex = rows === labelRows ? focusedIndex : focusRow ? rows.indexOf(focusRow) : -1;
    const [first, end] = labelWindow(rows.length);
    renderLabelWindow(rows, first, end, focusIndex === null || focusIndex < 0 ? null : focusIndex);
  }

  function drawCanvas(rows: readonly HeatmapRow[], domain: TimeDomain, tz: boolean): void {
    const W = Math.max(50, Math.floor(els.heatmapPlot.clientWidth));
    const totalHeight = rows.length * ROW_H;
    const viewportHeight = Math.min(totalHeight, els.heatmapBody.clientHeight);
    const scrollTop = els.heatmapBody.scrollTop;
    const dpr = window.devicePixelRatio || 1;
    const canvas = els.heatmapCanvas;
    // Reserve full scroll coordinates; the absolutely positioned bitmap
    // moves with the labels. A viewport of overscan above/below lets native
    // scrolling reuse pixels without resetting the canvas on every frame.
    els.heatmapPlot.style.height = totalHeight + "px";
    els.heatmapLabelResizer.style.top = scrollTop + "px";
    els.heatmapLabelResizer.style.height = viewportHeight + "px";
    if (
      rows === paintedRows && domain === paintedDomain && tz === paintedTz &&
      W === paintedWidth && dpr === paintedDpr &&
      viewportHeight === paintedViewportHeight &&
      els.heatmapPlot.offsetLeft === paintedOffsetLeft &&
      canvas.height > 0 &&
      scrollTop >= paintedTop && scrollTop + viewportHeight <= paintedBottom
    ) return;

    const firstRow = Math.max(0, Math.floor((scrollTop - viewportHeight) / ROW_H));
    const endRow = Math.min(rows.length, Math.ceil((scrollTop + 2 * viewportHeight) / ROW_H));
    const top = firstRow * ROW_H;
    const H = (endRow - firstRow) * ROW_H;
    const pixelWidth = Math.floor(W * dpr);
    const pixelHeight = Math.floor(H * dpr);
    if (canvas.width !== pixelWidth) canvas.width = pixelWidth;
    if (canvas.height !== pixelHeight) canvas.height = pixelHeight;
    canvas.style.top = top + "px";
    canvas.style.width = W + "px";
    canvas.style.height = H + "px";
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, W, H);

    const { tMin, tMax } = domain;

    // Pass 1: per-row density columns + global max (for normalization).
    // Uses tiled segments (ends clamped to the next start) so upload-lag
    // overlaps at segment seams don't double-count into a bright artifact.
    // Normalize against all hosts, so scrolling never changes a row's color.
    // Retain only the maximum, rather than a host-count × width pixel buffer.
    if (rows !== densityRows || domain !== densityDomain || W !== densityWidth) {
      colMax = 0;
      for (const row of rows) {
        const cols = accumulateDensity(row.tiled, tMin, tMax, W);
        for (const value of cols) {
          if (value > colMax) colMax = value;
        }
      }
      densityRows = rows;
      densityDomain = domain;
      densityWidth = W;
    }

    // Pass 2: draw buffered strips, then boot-change markers on top.
    for (let r = firstRow; r < endRow; r++) {
      const rowCols = accumulateDensity(rows[r]!.tiled, tMin, tMax, W);
      const y = r * ROW_H - top;
      // Alternating base background so empty rows stay visually distinct.
      ctx.fillStyle = r % 2 ? "#20203e" : "#191932";
      ctx.fillRect(0, y, W, ROW_H);
      // Paint density as coalesced runs of identical color (precomputed
      // palette + run-length merge; empty columns fall through to the base
      // background above).
      let runStart = -1;
      let runColor: string | null = null;
      for (let x = 0; x < W; x++) {
        const norm = colMax > 0 ? rowCols[x]! / colMax : 0;
        const color = norm > 0 ? densityPaletteColor(norm) : null;
        if (color !== runColor) {
          if (runColor !== null) {
            ctx.fillStyle = runColor;
            ctx.fillRect(runStart, y, x - runStart, ROW_H);
          }
          runColor = color;
          runStart = x;
        }
      }
      if (runColor !== null) {
        ctx.fillStyle = runColor;
        ctx.fillRect(runStart, y, W - runStart, ROW_H);
      }
      // Coverage gaps: a host that stopped reporting leaves a real hole
      // between segments (vs. the seamless rotation overlaps the tiling
      // removed). Mark each with a faint hatched band plus thin edge ticks
      // so it reads as "no data here", distinct from low-but-present
      // density. Sub-pixel gaps still get a 1px tick so they're not lost.
      for (const g of rows[r]!.gaps) {
        const gx0 = timeToX(Math.max(g.start, tMin), tMin, tMax, W);
        const gx1 = timeToX(Math.min(g.end, tMax), tMin, tMax, W);
        if (gx1 < 0 || gx0 > W) continue;
        const lo = Math.max(0, gx0);
        const hi = Math.min(W, gx1);
        const gw = Math.max(1, hi - lo);
        ctx.save();
        ctx.beginPath();
        ctx.rect(lo, y + 1, gw, ROW_H - 2);
        ctx.clip();
        ctx.fillStyle = "#15152a";
        ctx.fillRect(lo, y + 1, gw, ROW_H - 2);
        // Diagonal hatch.
        ctx.strokeStyle = "rgba(120,120,160,0.35)";
        ctx.lineWidth = 1;
        ctx.beginPath();
        for (let hx = lo - ROW_H; hx < hi + ROW_H; hx += 6) {
          ctx.moveTo(hx, y + ROW_H);
          ctx.lineTo(hx + ROW_H, y);
        }
        ctx.stroke();
        ctx.restore();
        // Edge ticks frame the hole so even a 1px gap stays visible.
        ctx.fillStyle = "rgba(150,150,190,0.6)";
        ctx.fillRect(Math.round(lo), y + 1, 1, ROW_H - 2);
        if (hi - lo > 2) ctx.fillRect(Math.round(hi) - 1, y + 1, 1, ROW_H - 2);
      }
      // Boot-change dividers: a consistent dashed cyan line so they read
      // as boundaries, never as a data spike.
      ctx.save();
      ctx.strokeStyle = "#00e5ff";
      ctx.lineWidth = 1;
      ctx.setLineDash([4, 3]);
      for (const b of bootTransitions(rows[r]!.segments)) {
        const bx = Math.round(timeToX(b.time, tMin, tMax, W)) + 0.5;
        ctx.beginPath();
        ctx.moveTo(bx, y + 1);
        ctx.lineTo(bx, y + ROW_H - 1);
        ctx.stroke();
      }
      ctx.restore();
      // Row separator.
      ctx.fillStyle = "#3a3a5e";
      ctx.fillRect(0, y + ROW_H - 1, W, 1);
    }

    // Faint full-height gridlines at each axis tick, drawn last so they sit
    // above the density strips. They project the tick labels below onto the
    // rows, which is what makes a segment's start/stop time readable off the
    // timeline instead of merely estimable.
    const ticks = axisTicks(domain, W, tz);
    ctx.strokeStyle = "rgba(120,120,160,0.18)";
    ctx.lineWidth = 1;
    for (const tick of ticks) {
      // Half-pixel offset so a 1px line lands on one device column.
      const gx = Math.round(tick.x) + 0.5;
      ctx.beginPath();
      ctx.moveTo(gx, 0);
      ctx.lineTo(gx, H);
      ctx.stroke();
    }

    drawAxis(ticks);
    paintedRows = rows;
    paintedDomain = domain;
    paintedTz = tz;
    paintedWidth = W;
    paintedDpr = dpr;
    paintedViewportHeight = viewportHeight;
    paintedOffsetLeft = els.heatmapPlot.offsetLeft;
    paintedTop = top;
    paintedBottom = endRow * ROW_H;
  }

  // Tick labels under the plot, offset by its actual position so they line
  // up with the gridlines on the canvas. Times, placement and dating are the
  // axis model's job (see heatmap-axis.ts); this only emits the DOM.
  function drawAxis(ticks: readonly AxisTick[]): void {
    els.heatmapAxis.textContent = "";
    for (const t of ticks) {
      const tick = document.createElement("div");
      tick.className = "tick";
      tick.style.left = (els.heatmapPlot.offsetLeft || LABEL_W()) + t.x + "px";
      tick.textContent = t.label;
      els.heatmapAxis.appendChild(tick);
    }
  }

  store.subscribe(["browse", "ui"], (state) => {
    assertInScheduledRender("browse-view render");
    const b = state.browse;
    if (els.heatmapHostFilter.value !== b.hostFilter) els.heatmapHostFilter.value = b.hostFilter;
    els.heatmapHostClear.disabled = b.hostFilter === "";
    els.heatmapHostCount.textContent =
      `${b.rows.length} of ${b.allRows.length} rows${b.rows.length ? "" : " · No matching hosts"}`;

    // Truncation banner.
    if (b.warning) {
      els.browseWarning.textContent = "⚠ " + b.warning;
      els.browseWarning.style.display = "";
    } else {
      els.browseWarning.textContent = "";
      els.browseWarning.style.display = "none";
    }

    // Status area.
    renderStatus(els.browseStatus, b.status);

    // Heatmap visibility BEFORE painting: the canvas width is measured from
    // the live layout, so the container must be displayed first.
    els.heatmapView.style.display = b.heatmapVisible ? "" : "none";

    // The Reset zoom control shows only while a sub-range is displayed.
    const zoomed =
      b.fullDomain &&
      b.domain &&
      (b.domain.tMin !== b.fullDomain.tMin || b.domain.tMax !== b.fullDomain.tMax);
    els.heatmapResetZoom.style.display = zoomed ? "" : "none";

    if (b.heatmapVisible && b.rows !== lastRows) {
      els.heatmapBody.scrollTop = 0;
      rebuildLabels(b.rows);
    } else if (b.heatmapVisible) {
      followLabelWindow(b.rows);
    }
    els.heatmapShowAllHosts.style.display = b.unfocusedRows ? "" : "none";

    if (!b.rows.length) {
      els.heatmapCanvas.height = 0;
      els.heatmapPlot.style.height = "0px";
      lastRows = b.rows;
      lastEpoch = -1;
    }
    if (!b.heatmapVisible || !b.rows.length || !b.domain || state.ui.tab !== "browse") return;

    if (
      b.rows !== lastRows ||
      b.domain !== lastDomain ||
      state.ui.useLocalTz !== lastTz ||
      b.renderEpoch !== lastEpoch ||
      els.heatmapBody.clientHeight !== lastHeight
    ) {
      drawCanvas(b.rows, b.domain, state.ui.useLocalTz);
      lastRows = b.rows;
      lastDomain = b.domain;
      lastTz = state.ui.useLocalTz;
      lastEpoch = b.renderEpoch;
      lastHeight = els.heatmapBody.clientHeight;
    }
  });
}
