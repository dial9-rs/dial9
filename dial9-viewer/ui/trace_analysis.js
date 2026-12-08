// trace_analysis.js - Derived analysis on parsed trace data
// Can be used in browser or Node.js

(function (exports) {
  "use strict";

  function getParser() {
    if (typeof require !== "undefined") {
      return require("./trace_parser.js");
    }
    if (typeof TraceParser !== "undefined") return TraceParser;
    throw new Error(
      "TraceParser not found. Load trace_parser.js before trace_analysis.js"
    );
  }

  const parser = getParser();
  const EVENT_TYPES = parser.EVENT_TYPES;
  const formatFrame = parser.formatFrame;

  function isCpuProfileSample(sample) {
    return sample.callchain.length > 0 && sample.source !== 1;
  }

  function hasCpuProfileSamples(cpuSamples) {
    return cpuSamples.some(isCpuProfileSample);
  }

  const PROCESS_RESOURCE_USAGE_EVENT = "ProcessResourceUsageEvent";

  function getTraceTimeRange(events, cpuSamples, customEvents) {
    const cpuProfileTimestamps = cpuSamples
      .filter(isCpuProfileSample)
      .map((s) => s.timestamp);
    const processResourceUsageTimestamps = (customEvents || [])
      .filter((e) => e.name === PROCESS_RESOURCE_USAGE_EVENT)
      .map((e) => e.timestamp)
      .filter((t) => Number.isFinite(t));
    const timestamps = events.length
      ? events.map((e) => e.timestamp)
      : cpuProfileTimestamps.length
        ? cpuProfileTimestamps
        : processResourceUsageTimestamps;
    if (!timestamps.length) return null;

    let minTs = timestamps[0];
    let maxTs = timestamps[0];
    for (const timestamp of timestamps) {
      if (timestamp < minTs) minTs = timestamp;
      if (timestamp > maxTs) maxTs = timestamp;
    }
    if (maxTs === minTs) maxTs = minTs + 1;
    return { minTs, maxTs, durationNs: maxTs - minTs };
  }

  function numericField(value) {
    if (value == null || value === "") return null;
    const n = Number(value);
    return Number.isFinite(n) ? n : null;
  }

  function processResourceUsageSample(ev) {
    const fields = ev.fields || {};
    const t = numericField(ev.timestamp);
    const userCpuNs = numericField(fields.user_cpu_ns);
    const systemCpuNs = numericField(fields.system_cpu_ns);
    if (
      t == null ||
      userCpuNs == null ||
      systemCpuNs == null ||
      userCpuNs < 0 ||
      systemCpuNs < 0
    ) {
      return null;
    }
    return {
      t,
      event: ev,
      userCpuNs,
      systemCpuNs,
      cpuTimeNs: userCpuNs + systemCpuNs,
    };
  }

  function buildProcessCpuUsageSeries(customEvents, availableParallelism) {
    const capacity = numericField(availableParallelism);
    const normalizedCapacity = capacity != null && capacity > 0 ? capacity : null;
    const samples = [];
    for (const ev of customEvents || []) {
      if (ev.name !== PROCESS_RESOURCE_USAGE_EVENT) continue;
      const sample = processResourceUsageSample(ev);
      if (sample) samples.push(sample);
    }
    samples.sort((a, b) => a.t - b.t);

    const intervals = [];
    let maxCores = 0;
    let totalWallNs = 0;
    let totalCpuNs = 0;

    for (let i = 1; i < samples.length; i++) {
      const prev = samples[i - 1];
      const cur = samples[i];
      const wallDeltaNs = cur.t - prev.t;
      const userDeltaNs = cur.userCpuNs - prev.userCpuNs;
      const systemDeltaNs = cur.systemCpuNs - prev.systemCpuNs;
      const cpuDeltaNs = userDeltaNs + systemDeltaNs;
      if (
        !(wallDeltaNs > 0) ||
        userDeltaNs < 0 ||
        systemDeltaNs < 0 ||
        cpuDeltaNs < 0
      ) {
        continue;
      }
      const cores = cpuDeltaNs / wallDeltaNs;
      if (!Number.isFinite(cores)) continue;
      const totalPercent = normalizedCapacity != null
        ? Math.min(100, (cores / normalizedCapacity) * 100)
        : null;
      intervals.push({
        start: prev.t,
        end: cur.t,
        t: cur.t,
        wallDeltaNs,
        userDeltaNs,
        systemDeltaNs,
        cpuDeltaNs,
        startCpuTimeNs: prev.cpuTimeNs,
        endCpuTimeNs: cur.cpuTimeNs,
        cores,
        totalPercent,
        startSample: prev,
        endSample: cur,
      });
      if (cores > maxCores) maxCores = cores;
      totalWallNs += wallDeltaNs;
      totalCpuNs += cpuDeltaNs;
    }

    return {
      samples,
      intervals,
      availableParallelism: normalizedCapacity,
      maxCores,
      avgCores: totalWallNs > 0 ? totalCpuNs / totalWallNs : 0,
    };
  }

  // ── Poll color heatmap ────────────────────────────────────────────────
  // Maps a poll duration in nanoseconds to a hex color string using a
  // log-scale ramp.
  //
  // Why log scale: poll durations span many orders of magnitude (≤100ns
  // common, occasional 100ms+ stalls). A linear ramp would either compress
  // most polls into a single color, or overwhelm the visualization with the
  // hottest few. Log scale gives roughly equal visual weight to each decade.
  //
  // Anchor stops are pinned to the viewer legend swatches so the legend stays
  // an honest reference. Stops between anchors are interpolated
  // linearly in RGB. Inputs below the floor (100ns) clamp to dim navy;
  // inputs above the ceiling (1s) clamp to deep red.
  //
  // The previous bucketed scheme (4 colors at fixed thresholds) is replaced
  // by this continuous version — see issue #450.
  const POLL_HEATMAP_STOPS = [
    { logNs: 2, rgb: [0x2a, 0x5a, 0x7a] }, // 100ns: dim navy (floor)
    { logNs: 4, rgb: [0x4f, 0xc3, 0xf7] }, // 10µs: cyan
    { logNs: 5, rgb: [0xff, 0x8a, 0x65] }, // 100µs: orange
    { logNs: 6, rgb: [0xff, 0x44, 0x44] }, // 1ms: bright red
    { logNs: 9, rgb: [0xff, 0x00, 0x00] }, // 1s+: pure red (ceiling)
  ];

  function _toHex2(n) {
    const h = Math.round(n).toString(16);
    return h.length === 1 ? "0" + h : h;
  }

  /**
   * Continuous, log-scale color heatmap for poll durations.
   * @param {number} durationNs poll duration in nanoseconds (≥ 0)
   * @returns {string} `#rrggbb` color
   */
  function pollHeatmapColor(durationNs) {
    const stops = POLL_HEATMAP_STOPS;
    if (!(durationNs > 0)) {
      const f = stops[0].rgb;
      return "#" + _toHex2(f[0]) + _toHex2(f[1]) + _toHex2(f[2]);
    }
    const lg = Math.log10(durationNs);
    if (lg <= stops[0].logNs) {
      const f = stops[0].rgb;
      return "#" + _toHex2(f[0]) + _toHex2(f[1]) + _toHex2(f[2]);
    }
    if (lg >= stops[stops.length - 1].logNs) {
      const f = stops[stops.length - 1].rgb;
      return "#" + _toHex2(f[0]) + _toHex2(f[1]) + _toHex2(f[2]);
    }
    // Find interpolation segment
    for (let i = 0; i < stops.length - 1; i++) {
      const a = stops[i],
        b = stops[i + 1];
      if (lg >= a.logNs && lg <= b.logNs) {
        const t = (lg - a.logNs) / (b.logNs - a.logNs);
        const r = a.rgb[0] + (b.rgb[0] - a.rgb[0]) * t;
        const g = a.rgb[1] + (b.rgb[1] - a.rgb[1]) * t;
        const bl = a.rgb[2] + (b.rgb[2] - a.rgb[2]) * t;
        return "#" + _toHex2(r) + _toHex2(g) + _toHex2(bl);
      }
    }
    // Unreachable
    const f = stops[stops.length - 1].rgb;
    return "#" + _toHex2(f[0]) + _toHex2(f[1]) + _toHex2(f[2]);
  }

  // Quantize a poll duration to a small fixed set of bucket colors. Used by
  // the viewer's LOD path to merge adjacent polls with identical color
  // into a single fillRect; with 16 quantization bins per decade-spanning
  // log scale, runs of "approximately equal" polls still fold into one
  // rectangle, which keeps zoomed-out rendering fast.
  // Per-bin color cache, keyed by `${NBINS}:${bin}`. The quantized color
  // depends ONLY on the bin index (≤ NBINS distinct values), but computing it
  // is expensive: log10 + pow + 5-stop interpolation + 3× hex formatting. This
  // function is called once PER POLL PER RENDER (millions of times on a large
  // trace), so without caching the formatting/interpolation dominated frame
  // time (~1.2s for 3.5M polls — measured). Caching collapses that to one
  // log10 + a multiply + an array lookup per poll.
  const _quantColorCache = new Map();
  function pollHeatmapColorQuantized(durationNs, bins) {
    const NBINS = bins || 24;
    const stops = POLL_HEATMAP_STOPS;
    const minLg = stops[0].logNs;
    const maxLg = stops[stops.length - 1].logNs;
    let lg;
    if (!(durationNs > 0)) lg = minLg;
    else lg = Math.log10(durationNs);
    if (lg < minLg) lg = minLg;
    if (lg > maxLg) lg = maxLg;
    const t = (lg - minLg) / (maxLg - minLg);
    const bin = Math.min(NBINS - 1, Math.floor(t * NBINS));
    const key = NBINS * 1000 + bin; // small int key; NBINS is tiny
    let color = _quantColorCache.get(key);
    if (color === undefined) {
      const lgBin = minLg + (bin / (NBINS - 1)) * (maxLg - minLg);
      const dBin = Math.pow(10, lgBin);
      color = pollHeatmapColor(dBin);
      _quantColorCache.set(key, color);
    }
    return color;
  }

  /**
   * Stateful merger that collapses adjacent same-color pixel-space bars (and
   * bursts of sub-pixel bars) into one rectangle per contiguous run.
   *
   * The viewer draws one bar per poll. A busy worker can have thousands of
   * polls landing in the same handful of pixel columns; emitting a separate
   * (min-width-1px) fillRect for each repaints the same column over and over,
   * which is pure overdraw — invisible to the user but expensive on the main
   * thread (this dominated the "drawing animation frames" cost). Folding them
   * into per-run rectangles makes draw cost scale with visible pixels, not
   * poll count. pollColor() is quantized so approximately-equal polls share a
   * color string and fold together.
   *
   * Returned as a {push, flush} pair (rather than a whole-array loop) so the
   * caller keeps its own iteration control — the binary-searched start index
   * and the early `break` once past the view's right edge, both of which keep
   * zoomed-in panning O(visible) instead of O(all polls).
   *
   * Bars MUST be pushed in ascending x1 order. A new run starts when a bar's
   * color differs from the current run OR it begins more than one pixel past
   * the current run's right edge (a real gap). Within a run the right edge is
   * extended; the emitted width is `max(right - left, minWidth)` so a run made
   * only of sub-pixel bars is still at least `minWidth` wide. Call `flush()`
   * once after the last `push` to emit the final run.
   *
   * @param {function} emit      (left, width, color) -> void; called per run.
   * @param {number} [minWidth]  Minimum rendered width per run (default 1).
   */
  function makeBarCoalescer(emit, minWidth) {
    const minW = minWidth || 1;
    let runStart = 0, runEnd = -2, runColor = null;
    return {
      push(x1, x2, color) {
        // Continue the current run only if same color AND the new bar starts
        // within 1px of the run's right edge (no visible gap between them).
        if (color === runColor && x1 <= runEnd + 1) {
          if (x2 > runEnd) runEnd = x2;
        } else {
          if (runColor !== null) {
            emit(runStart, Math.max(runEnd - runStart, minW), runColor);
          }
          runStart = x1;
          runEnd = x2;
          runColor = color;
        }
      },
      flush() {
        if (runColor !== null) {
          emit(runStart, Math.max(runEnd - runStart, minW), runColor);
          runColor = null;
        }
      },
    };
  }

  /**
   * Pixel-level LOD downsampling for a sorted span array.
   *
   * Fully zoomed out, a worker lane can have millions of spans (polls, parks,
   * active periods) mapping onto ~1500 pixels. Drawing one fillRect per span is
   * ~99.9% overdraw — invisible but multi-second (measured: ~2M fillRects,
   * ~1.5s/render). This returns at most ONE representative span per pixel
   * column: the span with the largest `weight` (e.g. longest duration) whose
   * START falls in that column. The caller then draws each representative with
   * its own real geometry and color, exactly as it drew every span before —
   * just over ≤ pw representatives instead of millions.
   *
   * Why "longest starting in this column" is the right representative: a long
   * span visually dominates its pixel (and the ones it covers), which is what a
   * profiler view should surface when zoomed out. A span starts in exactly one
   * column, so the representative count is ≤ (visible columns) ≤ pw. Long spans
   * keep their true width because the caller draws span.start→span.end.
   *
   * Spans MUST be sorted ascending by `start`. Iteration starts at `startIdx`
   * (from findFirstVisible) and breaks once a span starts past `viewEnd`, so
   * the scan is O(visible spans) and the OUTPUT is O(pixels).
   *
   * @param {Array} spans          sorted-by-start span array
   * @param {number} startIdx      first index to consider (findFirstVisible)
   * @param {number} viewStart     ns at left edge
   * @param {number} viewEnd       ns at right edge
   * @param {number} pw            pixel width of the lane
   * @param {function} weightOf    span -> number (larger wins the pixel column)
   * @returns {Array} representative spans (subset of `spans`, still sorted)
   */
  function pixelDownsampleSpans(spans, startIdx, viewStart, viewEnd, pw, weightOf) {
    const out = [];
    if (pw <= 0 || viewEnd <= viewStart) return out;
    const span2px = pw / (viewEnd - viewStart);
    let curPx = -1, bestSpan = null, bestW = -Infinity;
    for (let i = startIdx; i < spans.length; i++) {
      const s = spans[i];
      if (s.start > viewEnd) break;
      let px = ((s.start - viewStart) * span2px) | 0;
      if (px < 0) px = 0;
      else if (px >= pw) px = pw - 1;
      if (px !== curPx) {
        if (bestSpan !== null) out.push(bestSpan);
        curPx = px;
        bestSpan = s;
        bestW = weightOf(s);
      } else {
        const wgt = weightOf(s);
        // Selected spans have infinite weight. Keep the latest on that tie so
        // an earlier sub-pixel span cannot hide a following long span.
        if (wgt > bestW || wgt === Infinity) { bestW = wgt; bestSpan = s; }
      }
    }
    if (bestSpan !== null) out.push(bestSpan);
    return out;
  }

  /**
   * Per-pixel coverage histogram for a sorted, non-overlapping span array.
   *
   * Drawing each span at a 1px-minimum width (and dropping sub-pixel gaps)
   * makes a sparse, mostly-idle timeline look like one solid continuous bar
   * when zoomed out: thousands of tiny polls each inflate to a full pixel and
   * abut, while the gaps between them vanish. This instead computes, for each
   * of `pw` pixel columns, the FRACTION of that column's wall-clock time
   * actually covered by spans (0..1). The caller maps coverage→opacity so a
   * busy column reads solid and a 5%-busy column reads faint — an honest
   * density view rather than a misleading solid block.
   *
   * Spans MUST be sorted ascending by `start` and be non-overlapping (a single
   * task's polls satisfy this). A span straddling column boundaries is split
   * across columns proportionally. Returns a Float64Array of length `pw` with
   * values in [0, 1]. Scan is O(visible spans + pw).
   *
   * @param {Array<{start:number,end:number}>} spans  sorted, non-overlapping
   * @param {number} startIdx   first index to consider (findFirstVisible)
   * @param {number} viewStart  ns at left edge
   * @param {number} viewEnd    ns at right edge
   * @param {number} pw         pixel width
   * @returns {Float64Array} coverage per pixel column, each in [0,1]
   */
  function pixelCoverage(spans, startIdx, viewStart, viewEnd, pw) {
    const cov = new Float64Array(pw > 0 ? pw : 0);
    if (pw <= 0 || viewEnd <= viewStart) return cov;
    const nsPerPx = (viewEnd - viewStart) / pw;
    for (let i = startIdx; i < spans.length; i++) {
      const s = spans[i];
      if (s.start > viewEnd) break;
      if (s.end < viewStart) continue;
      // Clamp the span to the visible window.
      const a = s.start < viewStart ? viewStart : s.start;
      const b = s.end > viewEnd ? viewEnd : s.end;
      if (b <= a) continue;
      // Pixel columns this clamped span touches.
      let pxA = ((a - viewStart) / nsPerPx) | 0;
      let pxB = ((b - viewStart) / nsPerPx) | 0;
      if (pxA < 0) pxA = 0;
      if (pxB >= pw) pxB = pw - 1;
      if (pxA === pxB) {
        // Whole span inside one column: add its time fraction of the column.
        cov[pxA] += (b - a) / nsPerPx;
      } else {
        // First (partial) column.
        const firstColEnd = viewStart + (pxA + 1) * nsPerPx;
        cov[pxA] += (firstColEnd - a) / nsPerPx;
        // Fully-covered middle columns.
        for (let p = pxA + 1; p < pxB; p++) cov[p] += 1;
        // Last (partial) column.
        const lastColStart = viewStart + pxB * nsPerPx;
        cov[pxB] += (b - lastColStart) / nsPerPx;
      }
    }
    // Floating-point accumulation can nudge a fully-covered column slightly
    // over 1; clamp so callers can treat the value as an opacity directly.
    for (let p = 0; p < pw; p++) if (cov[p] > 1) cov[p] = 1;
    return cov;
  }

  /**
   * Reconstruct poll/park/active spans from raw events using a state machine.
   * @param {import('./trace_parser.js').TraceEvent[]} events - raw trace events
   * @param {number[]} workerIds - sorted worker IDs
   * @param {number} maxTs - end-of-trace timestamp for closing open spans
   * @returns {{
   *   workerSpans: Object<number, { polls: Array<{start: number, end: number, taskId?: number, spawnLocId?: string|null, spawnLoc?: string|null, schedulingDelay?: number}>, parks: Array<{start: number, end: number, schedWait: number}>, actives: Array<{start: number, end: number, ratio: number}>, cpuSampleTimes: number[] }>,
   *   perWorker: Object<number, import('./trace_parser.js').TraceEvent[]>,
   *   queueSamples: Array<{t: number, global: number}>,
   *   workerQueueSamples: Object<number, Array<{t: number, local: number}>>,
   *   maxLocalQueue: number,
   *   wakesByTask: Object<number, Array<{timestamp: number, wakerTaskId: number, targetWorker: number}>>,
   *   wakesByWorker: Object<number, Array<{timestamp: number, wakerTaskId: number, wokenTaskId: number}>>,
   * }}
   */
  function buildWorkerSpans(events, workerIds, maxTs, blockInPlaceGaps) {
    const workerSpans = {};
    const openPoll = {},
      openPark = {},
      openUnpark = {};

    // Build per-worker gap lookup for active-span suppression.
    // An active span that crosses any gap for its worker is discarded
    // (ADR-0002: the CPU-time delta mixes two threads and is meaningless).
    const gapsByW = {};
    if (blockInPlaceGaps && blockInPlaceGaps.length > 0) {
      for (const g of blockInPlaceGaps) {
        (gapsByW[g.workerId] ??= []).push(g);
      }
    }
    const openPollMeta = {};
    const workerQueueSamples = {};
    let maxLocalQueue = 1;
    const wakesByTask = {};
    const wakesByWorker = {};
    for (const w of workerIds) {
      workerSpans[w] = {
        polls: [],
        parks: [],
        actives: [],
        cpuSampleTimes: [],
      };
      workerQueueSamples[w] = [];
    }

    // Group events by worker and sort per-worker by timestamp
    // Also index wake events in the same pass
    const perWorker = {};
    for (const e of events) {
      if (e.eventType === EVENT_TYPES.WakeEvent) {
        (wakesByTask[e.wokenTaskId] ??= []).push({
          timestamp: e.timestamp,
          wakerTaskId: e.wakerTaskId,
          targetWorker: e.targetWorker,
        });
        (wakesByWorker[e.targetWorker] ??= []).push({
          timestamp: e.timestamp,
          wakerTaskId: e.wakerTaskId,
          wokenTaskId: e.wokenTaskId,
        });
      } else if (e.eventType !== EVENT_TYPES.QueueSample) {
        (perWorker[e.workerId] ??= []).push(e);
      }
    }
    for (const wEvents of Object.values(perWorker)) {
      wEvents.sort((a, b) => a.timestamp - b.timestamp);
    }
    for (const arr of Object.values(wakesByTask)) {
      arr.sort((a, b) => a.timestamp - b.timestamp);
    }
    for (const arr of Object.values(wakesByWorker)) {
      arr.sort((a, b) => a.timestamp - b.timestamp);
    }

    for (const [w, wEvents] of Object.entries(perWorker)) {
      for (const e of wEvents) {
        // Extract local queue samples inline
        if (
          e.eventType === EVENT_TYPES.PollStart ||
          e.eventType === EVENT_TYPES.WorkerPark ||
          e.eventType === EVENT_TYPES.WorkerUnpark
        ) {
          workerQueueSamples[w].push({ t: e.timestamp, local: e.localQueue });
          if (e.localQueue > maxLocalQueue) maxLocalQueue = e.localQueue;
        }

        if (e.eventType === EVENT_TYPES.PollStart) {
          // If there's already an open poll (no PollEnd arrived), close it
          // at this timestamp. This happens during block_in_place: the task
          // is still technically polling but the worker moved on to poll
          // another task on the replacement thread.
          if (openPoll[w] != null) {
            const meta = openPollMeta[w] || {
              taskId: 0,
              spawnLocId: 0,
              spawnLoc: null,
            };
            workerSpans[w].polls.push({
              start: openPoll[w],
              end: e.timestamp,
              taskId: meta.taskId,
              spawnLocId: meta.spawnLocId,
              spawnLoc: meta.spawnLoc,
              schedulingDelay: meta.schedulingDelay,
              openEnded: true, // no matching PollEnd; actual duration unknown
            });
          }
          openPoll[w] = e.timestamp;
          openPollMeta[w] = {
            taskId: e.taskId,
            spawnLocId: e.spawnLocId,
            spawnLoc: e.spawnLoc,
            schedulingDelay: e.schedulingDelay,
          };
        } else if (e.eventType === EVENT_TYPES.PollEnd) {
          if (openPoll[w] != null) {
            const meta = openPollMeta[w] || {
              taskId: 0,
              spawnLocId: 0,
              spawnLoc: null,
            };
            workerSpans[w].polls.push({
              start: openPoll[w],
              end: e.timestamp,
              taskId: meta.taskId,
              spawnLocId: meta.spawnLocId,
              spawnLoc: meta.spawnLoc,
              schedulingDelay: meta.schedulingDelay,
            });
            openPoll[w] = null;
          }
        } else if (e.eventType === EVENT_TYPES.WorkerPark) {
          // Close any open poll at park time. During block_in_place the
          // replacement thread may park while a task is mid-poll (the
          // PollEnd arrives later on a different active period).
          if (openPoll[w] != null) {
            const meta = openPollMeta[w] || {
              taskId: 0,
              spawnLocId: 0,
              spawnLoc: null,
            };
            workerSpans[w].polls.push({
              start: openPoll[w],
              end: e.timestamp,
              taskId: meta.taskId,
              spawnLocId: meta.spawnLocId,
              spawnLoc: meta.spawnLoc,
              schedulingDelay: meta.schedulingDelay,
              openEnded: true,
            });
            openPoll[w] = null;
          }
          openPark[w] = e.timestamp;
          if (openUnpark[w] != null) {
            const activeStart = openUnpark[w].timestamp;
            const activeEnd = e.timestamp;
            // Suppress active spans that cross a block-in-place gap.
            // The CPU-time delta mixes two threads and is meaningless.
            const wGaps = gapsByW[w];
            let crossesGap = false;
            if (wGaps) {
              for (const g of wGaps) {
                if (g.startNs >= activeEnd) break;
                if (g.endNs > activeStart) { crossesGap = true; break; }
              }
            }
            if (!crossesGap) {
              const wallDelta = activeEnd - activeStart;
              const cpuDelta = e.cpuTime - openUnpark[w].cpuTime;
              const ratio =
                wallDelta > 0 ? Math.min(cpuDelta / wallDelta, 1.0) : 1.0;
              workerSpans[w].actives.push({
                start: activeStart,
                end: activeEnd,
                ratio,
              });
            }
            openUnpark[w] = null;
          }
        } else if (e.eventType === EVENT_TYPES.WorkerUnpark) {
          // An unpark with a poll still open means the poll's PollEnd AND the
          // park that would have bounded it were both lost. The worker sat
          // parked meanwhile, so the poll was not running: do not draw a bar
          // over the park (#194) - `openPark[w]` is necessarily null here,
          // because a park event would already have closed the poll above.
          // Keep it as a zero-length open-ended poll, though: it consumed the
          // task's earlier wake, and its true end is unknown, so neither that
          // wake nor a later one may be handed to the task's next poll.
          if (openPoll[w] != null) {
            const meta = openPollMeta[w] || {
              taskId: 0,
              spawnLocId: 0,
              spawnLoc: null,
            };
            workerSpans[w].polls.push({
              start: openPoll[w],
              end: openPoll[w],
              taskId: meta.taskId,
              spawnLocId: meta.spawnLocId,
              spawnLoc: meta.spawnLoc,
              schedulingDelay: meta.schedulingDelay,
              openEnded: true,
            });
            openPoll[w] = null;
            openPollMeta[w] = null;
          }
          if (openPark[w] != null) {
            workerSpans[w].parks.push({
              start: openPark[w],
              end: e.timestamp,
              schedWait: e.schedWait,
            });
            openPark[w] = null;
          }
          openUnpark[w] = { timestamp: e.timestamp, cpuTime: e.cpuTime };
        }
      }
    }

    // Close any open park spans at trace end.
    // Open polls are discarded: a PollStart without a matching PollEnd
    // means the segment rotated mid-poll, not that the poll was long (#194).
    for (const w of workerIds) {
      if (openPark[w] != null)
        workerSpans[w].parks.push({ start: openPark[w], end: maxTs });
    }

    // Global queue samples
    const queueSamples = events
      .filter((e) => e.eventType === EVENT_TYPES.QueueSample)
      .map((e) => ({ t: e.timestamp, global: e.globalQueue }));

    return { workerSpans, perWorker, queueSamples, workerQueueSamples, maxLocalQueue, wakesByTask, wakesByWorker };
  }

  /**
   * Sum per-runtime global-queue depth into one process-wide timeline.
   *
   * Every runtime attached to the session emits one RuntimeMetricsEvent per
   * flush cycle and the recorder stamps them with the cycle's timestamp, so
   * grouping by `t` reconstructs the process-wide depth.
   *
   * @param {import('./trace_parser.js').RuntimeMetricsSample[]} runtimeMetrics
   * @returns {Array<{t: number, global: number}>} sorted by t
   */
  function sumGlobalQueueByCycle(runtimeMetrics) {
    const byTs = new Map();
    for (const s of runtimeMetrics) {
      byTs.set(s.t, (byTs.get(s.t) ?? 0) + s.globalQueue);
    }
    return [...byTs.entries()]
      .map(([t, global]) => ({ t, global }))
      .sort((a, b) => a.t - b.t);
  }

  /**
   * Sum per-runtime alive-task counts into one process-wide timeline.
   *
   * @param {import('./trace_parser.js').RuntimeMetricsSample[]} runtimeMetrics
   * @returns {Array<{t: number, count: number}>} sorted by t
   */
  function sumActiveTasksByCycle(runtimeMetrics) {
    // A single missing runtime contribution makes every process-wide sum
    // incomplete. Return no sampled series so callers can use lifecycle data
    // instead of rendering a plausible but false zero/partial total.
    if (runtimeMetrics.some((s) => s.aliveTasks == null)) return [];
    const byTs = new Map();
    for (const s of runtimeMetrics) {
      byTs.set(s.t, (byTs.get(s.t) ?? 0) + s.aliveTasks);
    }
    return [...byTs.entries()]
      .map(([t, count]) => ({ t, count }))
      .sort((a, b) => a.t - b.t);
  }

  /**
   * The process-wide global injection-queue timeline for a trace, from whichever
   * event generation the trace carries. THE one place that decision is made, so
   * every consumer (viewer queue track, skill scripts) reads the same series:
   *
   * - Current traces carry per-runtime `RuntimeMetricsEvent`s, summed per cycle.
   * - Traces predating them carry a single pre-summed `QueueSampleEvent` series,
   *   which `buildWorkerSpans` extracts as `queueSamples`.
   *
   * @param {import('./trace_parser.js').ParsedTrace} trace
   * @param {{queueSamples: Array<{t: number, global: number}>}} workerSpansResult
   *   the `buildWorkerSpans` result for the same trace (the legacy fallback)
   * @returns {Array<{t: number, global: number}>} sorted by t
   */
  function globalQueueSeries(trace, workerSpansResult) {
    const runtimeMetrics = trace.runtimeMetrics;
    if (runtimeMetrics && runtimeMetrics.length > 0) {
      return sumGlobalQueueByCycle(runtimeMetrics);
    }
    return workerSpansResult.queueSamples;
  }

  /**
   * The process-wide active-task timeline from whichever event generation the
   * trace carries:
   *
   * - Current traces carry per-runtime `RuntimeMetricsEvent`s, summed per cycle.
   * - The transitional QueueSample generation carries an already-summed
   *   `active_tasks` field in `legacyActiveTaskSamples`.
   * - Older traces fall back to spawn/terminate lifecycle deltas.
   *
   * Sampled counts are authoritative when available because they include tasks
   * that were already alive when a partial trace began.
   *
   * @param {import('./trace_parser.js').ParsedTrace} trace
   * @param {{activeTaskSamples: Array<{t: number, count: number}>}} taskTimeline
   *   the `buildActiveTaskTimeline` result for the same trace
   * @returns {Array<{t: number, count: number}>} sorted by t
   */
  function activeTaskSeries(trace, taskTimeline) {
    const runtimeMetrics = trace.runtimeMetrics;
    if (runtimeMetrics && runtimeMetrics.length > 0) {
      const sampled = sumActiveTasksByCycle(runtimeMetrics);
      if (sampled.length > 0) return sampled;
    }
    const legacySamples = trace.legacyActiveTaskSamples;
    if (legacySamples && legacySamples.length > 0) {
      return legacySamples;
    }
    return taskTimeline.activeTaskSamples;
  }

  /**
   * Attach CPU samples to the poll spans they fall within using binary search.
   * Mutates workerSpans poll objects (adds .cpuSamples[], .schedSamples[])
   * and sample objects (sets .spawnLoc and .inPoll).
   * @param {import('./trace_parser.js').CpuSample[]} cpuSamples
   * @param {Object} workerSpans - as returned by buildWorkerSpans
   * @returns {{ pollsWithCpuSamples: number, pollsWithSchedSamples: number }}
   */
  function attachCpuSamples(cpuSamples, workerSpans) {
    for (const sample of cpuSamples) {
      const spans = workerSpans[sample.workerId];
      if (!spans) {
        sample.spawnLoc = null;
        continue;
      }
      if (sample.source !== 1) spans.cpuSampleTimes.push(sample.timestamp);
      const polls = spans.polls;
      const ts = sample.timestamp;
      let lo = 0,
        hi = polls.length - 1,
        found = false;
      while (lo <= hi) {
        const mid = (lo + hi) >> 1;
        if (polls[mid].start <= ts) {
          lo = mid + 1;
        } else {
          hi = mid - 1;
        }
      }
      if (hi >= 0 && ts <= polls[hi].end) {
        const poll = polls[hi];
        if (sample.source === 1) {
          (poll.schedSamples ??= []).push(sample);
        } else {
          (poll.cpuSamples ??= []).push(sample);
        }
        sample.spawnLoc = poll.spawnLoc;
        found = true;
      }
      if (!found) sample.spawnLoc = null;
      // inPoll records whether the sample landed inside a poll, independent of
      // whether that poll's spawn location is known. For off-CPU samples this
      // is the blocking-vs-idle signal: in-poll = a task voluntarily blocked
      // mid-poll (real blocking); not-in-poll = a worker parked with no work
      // (idle, even though the park is itself a futex/condvar wait).
      sample.inPoll = found;
    }

    let pollsWithCpuSamples = 0;
    let pollsWithSchedSamples = 0;
    for (const w of Object.keys(workerSpans)) {
      for (const p of workerSpans[w].polls) {
        if (p.cpuSamples) pollsWithCpuSamples++;
        if (p.schedSamples) pollsWithSchedSamples++;
      }
    }
    return { pollsWithCpuSamples, pollsWithSchedSamples };
  }

  /**
   * Build active task count timeline from spawn/terminate timestamps.
   * @param {Map<number, number>} taskSpawnTimes
   * @param {Map<number, number>} taskTerminateTimes
   * @returns {{ activeTaskSamples: Array<{t: number, count: number}>, taskFirstPoll: Map<number, number> }}
   */
  function buildActiveTaskTimeline(taskSpawnTimes, taskTerminateTimes) {
    const activeTaskSamples = [];
    const taskFirstPoll = new Map();
    if (taskSpawnTimes && taskSpawnTimes.size > 0) {
      const taskEvents = [];
      for (const [taskId, t] of taskSpawnTimes) {
        taskFirstPoll.set(taskId, t);
        taskEvents.push({ t, delta: 1 });
      }
      for (const [, t] of taskTerminateTimes) {
        taskEvents.push({ t, delta: -1 });
      }
      taskEvents.sort((a, b) => a.t - b.t);
      let count = 0;
      for (const te of taskEvents) {
        count += te.delta;
        activeTaskSamples.push({ t: te.t, count: Math.max(0, count) });
      }
    }
    return { activeTaskSamples, taskFirstPoll };
  }

  /**
   * Whether an inferred readiness-to-poll pairing lies where every worker's
   * events are present (see trace_parser.js deriveCompleteWindow). Outside
   * that span the wake, spawn or poll that would contradict the pairing may be
   * in a file that is not loaded, so the pairing is not inferred.
   * @param {{start:number,end:number}|null|undefined} completeWindow
   * @param {number} readyTs
   * @param {number} pollStart
   */
  function inCompleteWindow(completeWindow, readyTs, pollStart) {
    if (completeWindow == null) return true;
    if (readyTs < completeWindow.start || pollStart > completeWindow.end) return false;
    // A poll whose start is not loaded ended at each cut: readiness at or
    // before one may have landed inside it, so it cannot explain a later poll.
    const cuts = completeWindow.cutPollEnds;
    if (cuts && cuts.length > 0) {
      let lo = 0, hi = cuts.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (cuts[mid] < readyTs) lo = mid + 1;
        else hi = mid;
      }
      if (lo < cuts.length && cuts[lo] < pollStart) return false;
    }
    return true;
  }

  /**
   * Compute scheduling delays. Prefer a poll's direct measurement; otherwise
   * use the most recent wake, adjusted for mid-poll wake arrivals.
   *
   * A wake makes its task runnable once, so it explains only the first poll of
   * the task that starts after it. A poll whose latest preceding wake was
   * already followed by another poll of the task has no observed wake of its
   * own (it was lost, or is in a file that is not loaded) and gets no inferred
   * delay. Inferred delays outside `opts.completeWindow` are dropped too.
   * @param {Object} workerSpans - as returned by buildWorkerSpans
   * @param {number[]} workerIds
   * @param {Object} wakesByTask - as returned by buildWorkerSpans
   * @param {{completeWindow?: {start:number,end:number}|null}} [opts]
   * @returns {Array<{wakeTime: number, pollTime: number, delay: number, taskId: number, wakerTaskId: number, worker: number, poll: Object}>}
   */
  function computeSchedulingDelays(workerSpans, workerIds, wakesByTask, opts) {
    const completeWindow = opts?.completeWindow;
    const pollsByTask = {};
    for (const w of workerIds) {
      for (const s of workerSpans[w].polls) {
        if (s.taskId) (pollsByTask[s.taskId] ??= []).push(s);
      }
    }
    for (const arr of Object.values(pollsByTask)) {
      arr.sort((a, b) => a.start - b.start);
    }

    const schedDelays = [];
    for (const w of workerIds) {
      for (const s of workerSpans[w].polls) {
        if (!s.taskId) continue;
        if (s.schedulingDelay != null) {
          const delay = s.schedulingDelay;
          if (delay > 0) {
            schedDelays.push({
              wakeTime: Math.max(0, s.start - delay),
              pollTime: s.start,
              delay,
              taskId: s.taskId,
              wakerTaskId: 0,
              worker: w,
              poll: s,
            });
          }
          continue;
        }
        const wakes = wakesByTask[s.taskId];
        if (!wakes || !wakes.length) continue;
        // Latest wake strictly before the poll: a wake at the poll's own start
        // lands within it and explains the next poll (see below).
        let lo = 0,
          hi = wakes.length - 1,
          best = -1;
        while (lo <= hi) {
          const mid = (lo + hi) >> 1;
          if (wakes[mid].timestamp < s.start) {
            best = mid;
            lo = mid + 1;
          } else hi = mid - 1;
        }
        if (best >= 0) {
          const wake = wakes[best];
          let effectiveWake = wake.timestamp;
          const taskPolls = pollsByTask[s.taskId];
          if (taskPolls) {
            // If the wake landed mid-poll (the task was already being polled
            // when it was woken), measure the delay from the end of that poll
            // rather than the wake itself. taskPolls is sorted by start and a
            // single task's polls never overlap, so at most one poll's
            // [start, end] can contain wake.timestamp. Binary search for the
            // rightmost poll with start <= wake.timestamp instead of linearly
            // scanning every poll of the task (which is O(P^2) for a
            // long-lived task with millions of polls).
            let plo = 0,
              phi = taskPolls.length - 1,
              pbest = -1;
            while (plo <= phi) {
              const pmid = (plo + phi) >> 1;
              if (taskPolls[pmid].start <= wake.timestamp) {
                pbest = pmid;
                plo = pmid + 1;
              } else phi = pmid - 1;
            }
            // The wake belongs to the first poll starting after it. Another
            // poll of the task in between already consumed it.
            const next = taskPolls[pbest + 1];
            if (next !== undefined && next.start < s.start) continue;
            if (pbest >= 0) {
              const p = taskPolls[pbest];
              // A poll closed without its own PollEnd (a block_in_place
              // handoff, or a lost PollEnd) ran for an unknown time past its
              // recorded end, so the wake may have landed inside it.
              if (p.openEnded) continue;
              // Preserve original semantics: only an earlier poll counts, and
              // the wake must fall within it (start <= wake is guaranteed by
              // the search above).
              if (p.start < s.start && wake.timestamp <= p.end)
                effectiveWake = p.end;
            }
          }
          const delay = s.start - effectiveWake;
          if (!inCompleteWindow(completeWindow, effectiveWake, s.start)) continue;
          if (delay > 0 && delay < 1e9) {
            schedDelays.push({
              wakeTime: effectiveWake,
              pollTime: s.start,
              delay,
              taskId: s.taskId,
              wakerTaskId: wake.wakerTaskId,
              worker: w,
              poll: s,
            });
          }
        }
      }
    }
    schedDelays.sort((a, b) => a.wakeTime - b.wakeTime);
    return schedDelays;
  }

  /**
   * For each poll of a selected task, find the most recent wake at or before
   * the poll's start, plus the "effective wake" time used to measure the
   * wake→poll scheduling delay.
   *
   * If that wake actually arrived while an EARLIER poll of the same task was
   * still running (the task was woken again mid-poll), the wait doesn't begin
   * until that earlier poll ends — so `effectiveWake` is bumped to that poll's
   * `end`.
   *
   * `polls` MUST be the task's polls sorted ascending by `start`; a single
   * task is polled on one worker at a time, so they are non-overlapping.
   * `wakes` MUST be sorted ascending by `timestamp`. Both lookups are binary
   * searches, so the whole pass is O(P·logP + P·logW) — NOT the O(P²) that a
   * per-poll linear scan over earlier polls costs for a task polled millions
   * of times. (This mirrors the binary-search fix in computeSchedulingDelays.)
   *
   * A wake explains only the first poll that starts after it, so a poll whose
   * latest preceding wake was already followed by an earlier poll gets null
   * (its own wake was not observed), and so does a pairing outside
   * `opts.completeWindow`.
   *
   * @param {Array<{start:number,end:number}>} polls  task polls, sorted by start
   * @param {Array<{timestamp:number}>} wakes          task wakes, sorted by timestamp
   * @param {{completeWindow?: {start:number,end:number}|null}} [opts]
   * @returns {Array<{wake:Object, effectiveWake:number}|null>} parallel to `polls`
   */
  function computePollWakes(polls, wakes, opts) {
    const completeWindow = opts?.completeWindow;
    const result = new Array(polls.length).fill(null);
    if (!wakes || wakes.length === 0) return result;
    for (let pi = 0; pi < polls.length; pi++) {
      const s = polls[pi];
      // Rightmost wake strictly before this poll's start. A wake at the poll's
      // own start lands within it and explains the next poll instead.
      let lo = 0, hi = wakes.length - 1, bi = -1;
      while (lo <= hi) {
        const mid = (lo + hi) >> 1;
        if (wakes[mid].timestamp < s.start) { bi = mid; lo = mid + 1; }
        else hi = mid - 1;
      }
      if (bi < 0) continue;
      const wake = wakes[bi];
      let effectiveWake = wake.timestamp;
      // Did that wake land inside an EARLIER poll (index < pi)? Polls are
      // sorted and non-overlapping, so only the rightmost poll starting at or
      // before the wake can contain it. At a shared boundary (end == wake ==
      // next.start) that is the later poll: the wake lands within the poll
      // starting at it, as in computeSchedulingDelays and the columnar store.
      // O(P·logP + P·logW) overall.
      let plo = 0, phi = pi - 1, pbest = -1;
      while (plo <= phi) {
        const pmid = (plo + phi) >> 1;
        if (polls[pmid].start <= wake.timestamp) { pbest = pmid; plo = pmid + 1; }
        else phi = pmid - 1;
      }
      // An earlier poll starting after the wake already consumed it.
      if (pbest + 1 < pi && polls[pbest + 1].start < s.start) continue;
      // A poll closed without its own PollEnd ran for an unknown time past its
      // recorded end, so the wake may have landed inside it.
      if (pbest >= 0 && polls[pbest].openEnded) continue;
      if (pbest >= 0 && wake.timestamp <= polls[pbest].end) effectiveWake = polls[pbest].end;
      const delay = s.start - effectiveWake;
      if (!inCompleteWindow(completeWindow, effectiveWake, s.start)) continue;
      if (delay >= 0 && delay < 1e9) result[pi] = { wake, effectiveWake };
    }
    return result;
  }

  /**
   * Default severity floor for "spawn-delay", in microseconds.
   *
   * Zero: the detectors RANK rather than threshold (see filterPointsOfInterest),
   * so nothing is hidden by default. The floor remains available as an explicit
   * caller/user filter. columnar-worker-spans.ts carries the same number; the
   * golden parity test pins them together.
   */
  const DEFAULT_SPAWN_DELAY_THRESHOLD_US = 0;

  /**
   * How many points a detector returns when the caller passes no `limit`.
   *
   * The detectors rank by severity instead of applying a fixed cutoff, because
   * a cutoff answers the wrong question in both directions: ">1ms" buries five
   * real outliers under ten thousand borderline matches on a busy trace, and
   * reports nothing at all on a fast one whose worst poll is 800us and still
   * worth looking at.
   */
  const POI_DEFAULT_WORST_N = 50;

  /**
   * The worst points of interest of one kind, ranked by severity.
   *
   * Selection is ALWAYS by `value` (the per-type severity), so `limit` keeps the
   * worst N however `sortByWorst` is set; `sortByWorst` then chooses only how
   * the survivors are PRESENTED - severity-first, or chronological. The worst 50
   * shown chronologically is a meaningful answer; the FIRST 50 chronologically
   * would silently drop every outlier after them.
   *
   * `opts.onTotal` receives the true match count before the cap, so a caller can
   * report "worst 50 of 12,431" rather than implying the detector found 50.
   *
   * @param {string} filterType - "sched" | "long-poll" | "cpu-sampled" | "wake-delay"
   *   | "uninstrumented" | "spawn-delay" | "off-cpu-active"
   * @param {Object} workerSpans
   * @param {number[]} workerIds
   * @param {Array} schedDelays - as returned by computeSchedulingDelays
   * @param {{ sortByWorst?: boolean, hasSchedWait?: boolean, taskInstrumented?: Map<number, boolean>, taskSpawnTimes?: Map<number, number>, completeWindow?: {start:number,end:number}|null, spawnDelayThresholdUs?: number, limit?: number, onTotal?: (n: number) => void }} opts
   * @returns {Array<{time: number, worker: number, type: string, value: number, span: Object, schedDelay?: Object}>}
   */
  function filterPointsOfInterest(
    filterType,
    workerSpans,
    workerIds,
    schedDelays,
    opts
  ) {
    const hasSchedWait = opts && opts.hasSchedWait;
    const cap =
      opts && typeof opts.limit === "number" && opts.limit > 0
        ? opts.limit
        : POI_DEFAULT_WORST_N;
    const points = [];
    let matched = 0;
    // Bounded retention: let the buffer grow to 2x the cap, then rank and drop
    // the tail. Without a threshold "long-poll" matches EVERY poll, so an
    // unbounded push would materialize a point per poll on a 13M-event trace.
    // Mirrors ColumnarWorkerSpans.pointsOfInterest; the parity test pins them.
    const compact = () => {
      points.sort((a, b) => b.value - a.value);
      points.length = Math.min(points.length, cap);
    };
    const add = (p) => {
      matched++;
      points.push(p);
      if (points.length >= cap * 2) compact();
    };

    for (const w of workerIds) {
      const spans = workerSpans[w];

      if (filterType === "sched") {
        for (const s of spans.parks) {
          // NaN = the park carries no kernel timing at all (missing data);
          // zero = the kernel kept it off-CPU for no time, which is not a delay.
          // Neither is a point of interest, and on a healthy trace the zeros are
          // the overwhelming majority of parks.
          if (hasSchedWait && s.schedWait > 0) {
            const wakeupShouldBe = s.end - s.schedWait;
            add({
              time: wakeupShouldBe,
              worker: w,
              type: "sched",
              value: s.schedWait,
              span: s,
            });
          }
        }
      } else if (filterType === "long-poll") {
        for (const s of spans.polls) {
          const durMs = (s.end - s.start) / 1e6;
          if (durMs > 0) {
            add({
              time: s.start,
              worker: w,
              type: "long-poll",
              value: durMs,
              span: s,
            });
          }
        }
      } else if (filterType === "cpu-sampled") {
        for (const s of spans.polls) {
          const cpuCount = s.cpuSamples ? s.cpuSamples.length : 0;
          const schedCount = s.schedSamples ? s.schedSamples.length : 0;
          // Carrying samples is a predicate, not a severity floor: a poll with
          // no samples has no profile to show, so it is not a candidate.
          if (cpuCount + schedCount > 0) {
            add({
              time: s.start,
              worker: w,
              type: "cpu-sampled",
              value: (s.end - s.start) / 1e6,
              span: s,
            });
          }
        }
      } else if (filterType === "off-cpu-active" && opts && opts.hasWorkerCpuTime) {
        for (const a of spans.actives) {
          const wall = a.end - a.start;
          // Ranked by how much of the period was spent OFF the CPU, with no
          // "busy for 1ms" or "under 50% on-CPU" gate: those cutoffs hid a
          // 900us period that was 95% descheduled behind a 2ms one that was
          // 49%. A fully on-CPU period scores 0 and is not a point of interest.
          const offCpu = (1 - a.ratio) * wall;
          if (offCpu > 0) {
            add({
              time: a.start,
              worker: w,
              type: "off-cpu-active",
              value: offCpu,
              span: a,
            });
          }
        }
      }
    }

    if (filterType === "wake-delay") {
      // The first poll belongs to the separate spawn-delay detector. TaskMeta
      // also measures it, but surfacing it here would list the same wait twice.
      const firstPollStart = new Map();
      for (const w of workerIds) {
        for (const poll of workerSpans[w].polls) {
          if (!poll.taskId) continue;
          const current = firstPollStart.get(poll.taskId);
          if (current === undefined || poll.start < current) {
            firstPollStart.set(poll.taskId, poll.start);
          }
        }
      }
      for (const sd of schedDelays) {
        if (sd.delay <= 0) continue;
        const spawnTs = opts?.taskSpawnTimes?.get(sd.taskId);
        if (
          sd.poll.schedulingDelay != null &&
          firstPollStart.get(sd.taskId) === sd.pollTime &&
          spawnTs !== undefined &&
          spawnTs < sd.pollTime &&
          // spawn-delay lists this poll only inside the complete window.
          inCompleteWindow(opts?.completeWindow, spawnTs, sd.pollTime)
        ) {
          continue;
        }
        add({
          time: sd.wakeTime,
          worker: sd.worker,
          type: "wake-delay",
          value: sd.delay / 1000,
          span: sd.poll,
          schedDelay: sd,
        });
      }
    }

    if (filterType === "uninstrumented" && opts && opts.taskInstrumented) {
      for (const w of workerIds) {
        for (const s of workerSpans[w].polls) {
          if (s.taskId && opts.taskInstrumented.get(s.taskId) === false) {
            add({
              time: s.start,
              worker: w,
              type: "uninstrumented",
              value: (s.end - s.start) / 1e6,
              span: s,
            });
          }
        }
      }
    }

    if (filterType === "spawn-delay" && opts && opts.taskSpawnTimes) {
      const thresholdNs = spawnDelayThresholdNs(opts.spawnDelayThresholdUs);
      // A task's first poll can land on any worker, so the minimum has to be
      // taken GLOBALLY: a per-worker one reports the first poll on THAT worker.
      const firstPoll = new Map();
      for (const w of workerIds) {
        for (const s of workerSpans[w].polls) {
          if (!s.taskId) continue;
          const cur = firstPoll.get(s.taskId);
          if (cur === undefined || s.start < cur.span.start) {
            firstPoll.set(s.taskId, { worker: w, span: s });
          }
        }
      }
      for (const [taskId, f] of firstPoll) {
        // Unknown spawn: task tracking off, or it fell outside a windowed load.
        const spawnTs = opts.taskSpawnTimes.get(taskId);
        if (spawnTs === undefined) continue;
        // The first poll in view is the first poll only where every worker's
        // events are present.
        if (!inCompleteWindow(opts.completeWindow, spawnTs, f.span.start)) continue;
        const delay = f.span.start - spawnTs;
        if (delay > thresholdNs) {
          add({
            time: spawnTs,
            worker: f.worker,
            type: "spawn-delay",
            value: delay / 1000,
            span: f.span,
          });
        }
      }
    }

    compact();
    if (opts && opts.onTotal) opts.onTotal(matched);
    // `compact` left the survivors severity-ranked, so only the chronological
    // presentation needs a re-sort.
    if (!(opts && opts.sortByWorst)) points.sort((a, b) => a.time - b.time);
    return points;
  }

  /**
   * Zero is honoured; anything non-finite or negative falls back to the default
   * rather than admitting every task.
   * @param {number|undefined} thresholdUs
   * @returns {number}
   */
  function spawnDelayThresholdNs(thresholdUs) {
    const us =
      typeof thresholdUs === "number" && Number.isFinite(thresholdUs) && thresholdUs >= 0
        ? thresholdUs
        : DEFAULT_SPAWN_DELAY_THRESHOLD_US;
    return us * 1000;
  }

  /**
   * Deterministic warm (red/orange) color for a frame, hashed from its name.
   * Shared by the on-screen canvas (flamegraph.js) and the SVG export
   * (flamegraph_export.js) so an exported graph matches what the user sees.
   * @param {string} name frame name
   * @returns {string} an `hsl(...)` color string
   */
  function flamegraphColor(name) {
    let h = 0;
    for (let i = 0; i < name.length; i++) h = (h * 31 + name.charCodeAt(i)) | 0;
    const hue = 10 + (Math.abs(h) % 40);
    const sat = 60 + (Math.abs(h >> 8) % 30);
    const lit = 40 + (Math.abs(h >> 16) % 15);
    return `hsl(${hue},${sat}%,${lit}%)`;
  }

  function flamegraphFrame(symbol, location) {
    const formatted = formatFrame({ symbol: symbol, location: location || null });
    return {
      key: symbol,
      text: formatted.text,
      location: location || null,
      docsUrl: formatted.docsUrl,
    };
  }

  /**
   * Convert a server-built aggregate tree into the same display/identity shape
   * as buildFlamegraphTree. Display names use formatFrame; child maps remain
   * keyed by the unshortened symbol so equal-looking labels never merge.
   */
  function buildFlamegraphTreeFromApi(root, frameCache) {
    const cache = frameCache || new Map();

    function visit(node, isRoot) {
      const rawName = node.fullName || node.name;
      const location = node.location || null;
      const cacheKey = `${rawName}\u0000${location || ""}`;
      let frame = cache.get(cacheKey);
      if (frame === undefined) {
        frame = flamegraphFrame(rawName, location);
        cache.set(cacheKey, frame);
      }
      const children = new Map();
      for (const child of node.children || []) {
        const formattedChild = visit(child, false);
        children.set(formattedChild.fullName || formattedChild.name, formattedChild);
      }
      const formatted = {
        name: frame.text,
        children: children,
        count: node.count,
        self: node.self,
      };
      if (!isRoot || rawName !== "(all)") formatted.fullName = rawName;
      if (frame.location) formatted.location = frame.location;
      if (frame.docsUrl) formatted.docsUrl = frame.docsUrl;
      return formatted;
    }
    return visit(root, true);
  }

  /**
   * Build a flamegraph tree from CPU samples with reversed callchains.
   * @param {import('./trace_parser.js').CpuSample[]} samples
   * @param {Map} callframeSymbols
   * @param {{weightKey?: string, allocWeightKey?: string, callchainStartKey?: string}} [opts]
   * @returns {{ name: string, children: Map, count: number, self: number }}
   */
  function buildFlamegraphTree(samples, callframeSymbols, opts) {
    const weightKey = opts && opts.weightKey;
    const allocWeightKey = opts && opts.allocWeightKey;
    const callchainStartKey = opts && opts.callchainStartKey;
    const weighted = allocWeightKey != null;
    const root = {
      name: "(all)",
      children: new Map(),
      count: 0,
      self: 0,
    };
    if (weighted && samples.length > 0) {
      root.allocCount = 0;
    }
    // Symbol expansion and frame formatting depend only on the raw address.
    // Large heap profiles revisit a small symbol table millions of times, so
    // resolve each address once per build instead of once per sample.
    const framesByAddr = new Map();

    function resolveFrames(addr) {
      const entry = callframeSymbols.get(addr);
      if (!Array.isArray(entry)) {
        if (typeof entry === "string") return flamegraphFrame(entry, null);
        return entry
          ? flamegraphFrame(entry.symbol, entry.location)
          : flamegraphFrame(addr || "??", null);
      }

      // Expand inlined frames. Per blazesym, an array entry is ordered
      // [outermost, ..., innermost]: entry[0] is the real function at this
      // address, and entry[i>0] are inlined callees (entry[0] calls entry[1]
      // calls entry[2], etc.). To walk the call graph caller→callee while
      // descending the flamegraph tree, iterate 0 → N. Skip nullish slots
      // that can appear in sparse arrays (rare, but can happen if inline
      // SymbolTableEntry events arrive before their depth=0 sibling).
      const frames = [];
      for (let fi = 0; fi < entry.length; fi++) {
        const resolved = entry[fi];
        if (fi > 0 && !resolved) continue;
        frames.push(
          resolved
            ? flamegraphFrame(resolved.symbol, resolved.location)
            : flamegraphFrame(addr || "??", null),
        );
      }
      return frames;
    }

    function newNode(frame) {
      const node = {
        name: frame.text,
        fullName: frame.key,
        location: frame.location,
        docsUrl: frame.docsUrl,
        children: new Map(),
        count: 0,
        self: 0,
      };
      if (weighted) {
        node.allocCount = 0;
      }
      return node;
    }

    // Heap profiles always carry both weight axes. Keeping this path separate
    // removes two optional-value branches from every visited stack frame.
    if (weighted) {
      for (const s of samples) {
        const w = weightKey != null ? s[weightKey] : s.weight != null ? s.weight : 1;
        const aw = s[allocWeightKey];
        const start = callchainStartKey != null ? s[callchainStartKey] : 0;
        let node = root;
        node.count += w;
        node.allocCount += aw;
        for (let ci = s.callchain.length - 1; ci >= start; ci--) {
          const addr = s.callchain[ci];
          let frames = framesByAddr.get(addr);
          if (frames === undefined) {
            frames = resolveFrames(addr);
            framesByAddr.set(addr, frames);
          }
          if (Array.isArray(frames)) {
            for (const frame of frames) {
              let child = node.children.get(frame.key);
              if (child === undefined) {
                child = newNode(frame);
                node.children.set(frame.key, child);
              }
              node = child;
              node.count += w;
              node.allocCount += aw;
            }
          } else {
            let child = node.children.get(frames.key);
            if (child === undefined) {
              child = newNode(frames);
              node.children.set(frames.key, child);
            }
            node = child;
            node.count += w;
            node.allocCount += aw;
          }
        }
        node.self += w;
        node.selfAllocCount = (node.selfAllocCount || 0) + aw;
      }
      return root;
    }

    for (const s of samples) {
      const w = weightKey != null ? s[weightKey] : s.weight != null ? s.weight : 1;
      const aw = s.allocWeight;
      const start = callchainStartKey != null ? s[callchainStartKey] : 0;
      let node = root;
      node.count += w;
      if (aw != null) node.allocCount = (node.allocCount || 0) + aw;
      for (let ci = s.callchain.length - 1; ci >= start; ci--) {
        const addr = s.callchain[ci];
        let frames = framesByAddr.get(addr);
        if (frames === undefined) {
          frames = resolveFrames(addr);
          framesByAddr.set(addr, frames);
        }
        if (Array.isArray(frames)) {
          for (const frame of frames) {
            let child = node.children.get(frame.key);
            if (child === undefined) {
              child = newNode(frame);
              node.children.set(frame.key, child);
            }
            node = child;
            node.count += w;
            if (aw != null) node.allocCount = (node.allocCount || 0) + aw;
          }
        } else {
          let child = node.children.get(frames.key);
          if (child === undefined) {
            child = newNode(frames);
            node.children.set(frames.key, child);
          }
          node = child;
          node.count += w;
          if (aw != null) node.allocCount = (node.allocCount || 0) + aw;
        }
      }
      node.self += w;
      if (aw != null) node.selfAllocCount = (node.selfAllocCount || 0) + aw;
    }
    return root;
  }

  /**
   * Flatten a flamegraph tree into drawable nodes, filtering out nodes < 0.1%.
   * @param {{ name: string, children: Map, count: number, self: number }} root
   * @param {number} total - total sample count
   * @returns {{ nodes: Array<{name: string, depth: number, x: number, w: number, count: number, self: number}>, maxDepth: number }}
   */
  function flattenFlamegraph(root, total) {
    const nodes = [];
    let maxD = 0;
    function walk(node, depth, xStart) {
      const w = node.count / total;
      if (w < 0.001) return;
      nodes.push({
        name: node.name,
        depth,
        x: xStart,
        w,
        count: node.count,
        self: node.self,
      });
      if (depth > maxD) maxD = depth;
      const kids = [...node.children.values()].sort(
        (a, b) => b.count - a.count
      );
      let cx = xStart;
      for (const child of kids) {
        walk(child, depth + 1, cx);
        cx += child.count / total;
      }
    }
    const kids = [...root.children.values()].sort(
      (a, b) => b.count - a.count
    );
    let cx = 0;
    for (const child of kids) {
      walk(child, 0, cx);
      cx += child.count / total;
    }
    return { nodes, maxDepth: maxD };
  }

  /**
   * Build flamegraph data from samples (convenience wrapper).
   * @param {import('./trace_parser.js').CpuSample[]} samples
   * @param {Map} callframeSymbols
   * @returns {{ nodes: Array, maxDepth: number, totalSamples: number } | null}
   */
  function buildFgData(samples, callframeSymbols) {
    if (!samples.length) return null;
    const tree = buildFlamegraphTree(samples, callframeSymbols);
    const result = flattenFlamegraph(tree, samples.length);
    return {
      nodes: result.nodes,
      maxDepth: result.maxDepth,
      totalSamples: samples.length,
    };
  }

  /**
   * Index every poll by its owning task id, sorted by start. Polls with no
   * task id (taskId 0/falsy, e.g. block-in-place stubs) are skipped — they
   * carry no task to attribute a span to.
   * @param {Object} workerSpans per-worker `{polls}` from {@link buildWorkerSpans}
   * @returns {Map<number, Array<{start:number, end:number, workerId:number}>>}
   */
  function indexPollsByTask(workerSpans) {
    const byTask = new Map();
    for (const [w, spans] of Object.entries(workerSpans)) {
      const workerId = Number(w);
      for (const p of spans.polls) {
        if (!p.taskId) continue;
        let arr = byTask.get(p.taskId);
        if (!arr) { arr = []; byTask.set(p.taskId, arr); }
        arr.push({ start: p.start, end: p.end, workerId });
      }
    }
    for (const arr of byTask.values()) arr.sort((a, b) => a.start - b.start);
    return byTask;
  }

  /**
   * Resolve the task that owns a span, from its first (enter) segment: the poll
   * on `segment.workerId` whose window covers `segment.start`. Returns the
   * task id, or null when no poll overlaps (span emitted outside any poll).
   *
   * Binary search — this runs once per span, and a worker's poll list holds
   * hundreds of thousands of entries on a >10M-event trace, so a linear scan
   * here would be O(#spans × #polls). A worker's polls are sorted ascending by
   * `start` and non-overlapping (built in {@link buildWorkerSpans} from that
   * worker's events in timestamp order), so the covering poll is unique.
   * @param {{start:number, workerId:number}} firstSeg
   * @param {Object} workerSpans per-worker `{polls}` from {@link buildWorkerSpans}
   * @returns {number|null}
   */
  function resolveSpanTask(firstSeg, workerSpans) {
    if (!firstSeg) return null;
    const polls = workerSpans[firstSeg.workerId]?.polls;
    if (!polls) return null;
    const t = firstSeg.start;
    let lo = 0, hi = polls.length - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (polls[mid].end < t) lo = mid + 1;
      else if (polls[mid].start > t) hi = mid - 1;
      else return polls[mid].taskId ? polls[mid].taskId : null;
    }
    return null;
  }

  /**
   * Reconstruct a span's active segments from its owning task's polls.
   *
   * A span entered with a guard held across `.await` points is emitted as a
   * single SpanEnter/SpanExit pair covering the whole request, even though the
   * task was only on-CPU during a handful of polls scattered across that
   * window (and possibly across several workers). Trusting the raw segment
   * would report the entire await as "active" and draw no idle gap.
   *
   * Instead, intersect each raw segment with the task's polls: the overlaps are
   * the true on-CPU segments, and the space between them is idle. Intersecting
   * per-segment (rather than over the span's whole `[start,end]`) keeps
   * multi-poll spans that already carry per-poll segments unchanged, and avoids
   * attributing between-segment gaps to the span.
   *
   * `taskPolls` MUST be sorted ascending by `start` (as {@link indexPollsByTask}
   * returns) AND non-overlapping: a task is polled on one worker at a time, so
   * its polls do not overlap even when merged across workers. That invariant
   * makes `end` monotonic too, which the binary search below relies on. Returns
   * the raw segments unchanged when the task has no polls.
   * @param {Array<{start:number, end:number, workerId:number}>} rawSegments sorted by start
   * @param {Array<{start:number, end:number, workerId:number}>|undefined} taskPolls sorted by start, non-overlapping
   * @returns {Array<{start:number, end:number, workerId:number}>}
   */
  function reconstructSpanSegments(rawSegments, taskPolls) {
    if (!taskPolls || taskPolls.length === 0) return rawSegments;
    const out = [];
    for (const seg of rawSegments) {
      // Binary search for the first poll that could overlap this segment, i.e.
      // the first poll whose end is >= seg.start. Polls are non-overlapping so
      // `end` is monotonic; a linear scan here would be O(#polls) per segment.
      let lo = 0, hi = taskPolls.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (taskPolls[mid].end < seg.start) lo = mid + 1;
        else hi = mid;
      }
      for (let i = lo; i < taskPolls.length; i++) {
        const p = taskPolls[i];
        if (p.start > seg.end) break; // past the segment; no further overlaps
        const a = Math.max(p.start, seg.start);
        const b = Math.min(p.end, seg.end);
        if (b > a) out.push({ start: a, end: b, workerId: p.workerId });
      }
    }
    // Defensive fallback for direct callers: through buildSpanData the taskId is
    // resolved from a poll covering segments[0].start, so that poll always
    // intersects and `out` is non-empty. A direct caller passing a window that
    // falls entirely between the task's polls keeps its raw segments so the
    // span still renders rather than vanishing.
    return out.length > 0 ? out : rawSegments;
  }

  function singleEventActiveSegments(start, end, taskPolls) {
    if (!taskPolls || taskPolls.length === 0) return [];
    const out = [];
    let lo = 0, hi = taskPolls.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (taskPolls[mid].end <= start) lo = mid + 1;
      else hi = mid;
    }
    for (let i = lo; i < taskPolls.length; i++) {
      const poll = taskPolls[i];
      if (poll.start >= end) break;
      const overlapStart = Math.max(poll.start, start);
      const overlapEnd = Math.min(poll.end, end);
      if (overlapEnd > overlapStart) {
        out.push({ start: overlapStart, end: overlapEnd, workerId: poll.workerId });
      }
    }
    return out;
  }

  function timestampIsInHandoffGap(timestamp, handoffGaps) {
    if (handoffGaps) {
      for (const gap of handoffGaps) {
        if (gap.startNs > timestamp) break;
        if (timestamp < gap.endNs) return true;
      }
    }
    return false;
  }

  function workerForTidAt(bindings, timestamp, handoffGaps) {
    if (timestampIsInHandoffGap(timestamp, handoffGaps)) return undefined;
    if (!bindings || bindings.length === 0) return undefined;
    let lo = 0, hi = bindings.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (bindings[mid].timestamp <= timestamp) lo = mid + 1;
      else hi = mid;
    }
    return lo === 0 ? undefined : bindings[lo - 1].workerId;
  }

  /**
   * Build span data structures from custom events.
   * Groups SpanEnter/SpanExit pairs into spans with segments (one per poll).
   * SpanCloseEvent finalizes a span and enables span ID recycling. Annotated
   * single-event spans already carry both lifecycle endpoints.
   *
   * New producers write the owning `dial9.tokio.task_id` directly on span
   * events. Legacy producers wrote `worker_id`; for those, the owning task is
   * inferred from the poll covering the first enter. When `workerSpans` is
   * supplied, each span's active segments are reconstructed from that task's
   * poll timeline instead of trusting the raw on-wire SpanEnter/SpanExit
   * segments (see `reconstructSpanSegments`).
   * @param {Array<{name: string, timestamp: number, fields: Object}>} customEvents
   * @param {Object} [workerSpans] per-worker `{polls}` from {@link buildWorkerSpans};
   *   when present, enables poll-based active/idle reconstruction.
   * @param {Map<number,Array<{timestamp:number,workerId:number}>>} [tidBindings]
   *   historical OS thread id → worker bindings used at the span start.
   * @param {Array<{fromTid:number,toTid:number,startNs:number,endNs:number}>} [blockInPlaceGaps]
   *   handoff intervals where thread-derived worker attribution is unknown.
   * @returns {{
   *   allSpans: Array<{start: number, end: number, spanId: string, spanName: string, fields: Object, parentSpanId: string|null, segments: Array<{start: number, end: number, workerId: number}>, activeNs: number, taskId: number|null, depth: number}>,
   *   spanMeta: Map<string, {spanName: string, fields: Object, parentSpanId: string|null}>,
   *   maxDepth: number,
   *   unmatchedSpans: Array<{start: number, spanId: string, workerId: number, spanName: string, fields: Object, parentSpanId: string|null}>,
   *   childrenByParent: Map<string|null, string[]>,
   * }}
   */
  function buildSpanData(customEvents, workerSpans, tidBindings, blockInPlaceGaps) {
    // Events are only ordered within a single worker's stream. Cross-worker
    // interleaving can produce globally out-of-order timestamps, so we must
    // sort before processing to ensure close events are seen after all
    // enter/exit pairs that precede them in wall-clock time.
    customEvents = [...customEvents].sort((a, b) => a.timestamp - b.timestamp);
    // Key by span_id only — a span may be polled on different workers.
    const openEnters = new Map(); // spanId → {timestamp, workerId, taskId}
    // Live span records keyed by spanId. Moved to closedSpans on SpanClose.
    const spanMap = new Map(); // spanId → {spanName, fields, parentSpanId, taskId, segments}
    const closedSpans = []; // finalized span records (after SpanClose or end-of-trace)
    const spanMeta = new Map();

    const TOKIO_TASK_ID_FIELD = "dial9.tokio.task_id";
    const BASE_ENTER_FIELDS = new Set(["worker_id", TOKIO_TASK_ID_FIELD, "span_id", "span_instance_id", "tid", "parent_span_id", "span_name"]);
    const BASE_EXIT_FIELDS = new Set(["worker_id", TOKIO_TASK_ID_FIELD, "span_id", "span_instance_id", "tid", "span_name"]);
    let singleEventOrdinal = 0;
    const handoffGapsByTid = new Map();
    for (const gap of blockInPlaceGaps || []) {
      for (const tid of [gap.fromTid, gap.toTid]) {
        let gaps = handoffGapsByTid.get(tid);
        if (!gaps) {
          gaps = [];
          handoffGapsByTid.set(tid, gaps);
        }
        gaps.push(gap);
      }
    }

    function finalizeSpan(spanId) {
      const rec = spanMap.get(spanId);
      if (rec && rec.segments.length > 0) {
        closedSpans.push({ spanId, ...rec });
      }
      spanMap.delete(spanId);
    }

    for (const ev of customEvents) {
      if (ev.singleEventSpan != null) {
        // Completed single-event spans need neither pairing nor a close record.
        // The ordinal is local to projections in packed-timestamp order, making
        // the synthetic id deterministic and identical in both storage paths.
        const spanId = `single-event:${singleEventOrdinal++}`;
        const projected = ev.singleEventSpan;
        const start = projected.start;
        const end = projected.end;
        const taskId = projected.taskId;
        const handoffGaps = projected.threadId != null
          ? handoffGapsByTid.get(projected.threadId)
          : undefined;
        const mappedWorker = timestampIsInHandoffGap(start, handoffGaps)
          ? undefined
          : projected.workerId ??
            (projected.threadId != null
              ? workerForTidAt(
                  tidBindings?.get(projected.threadId),
                  start,
                  handoffGaps,
                )
              : undefined);
        // 255 is dial9's UNKNOWN worker. It keeps an event with no runtime
        // attribution out of real worker lanes without inventing worker 0.
        const workerId = mappedWorker ?? 255;
        const rec = {
          spanName: projected.name,
          spanType: projected.spanType,
          fields: projected.fields,
          units: projected.units,
          parentSpanId: null,
          segments: [{ start, end, workerId }],
          taskId,
          singleEventStart: start,
          singleEventEnd: end,
        };
        closedSpans.push({ spanId, ...rec });
        spanMeta.set(spanId, {
          spanName: projected.name,
          spanType: projected.spanType,
          fields: projected.fields,
          units: projected.units,
          parentSpanId: null,
        });
        continue;
      }

      // Span events are recognized by name. The built-in tracing layer emits
      // dynamic schema names "SpanEnter:{target}::{name}:{file}:{line}". A
      // hand-written `#[derive(TraceEvent)]` struct's wire name is its Rust
      // identifier, which cannot contain ':', so we also accept the "SpanEnter__"
      // prefix (a struct named e.g. `SpanEnter__MyOp`) and the exact legacy
      // names. The suffix only distinguishes schemas; classification ignores it.
      if (
        ev.name.startsWith("SpanEnter:") ||
        ev.name.startsWith("SpanEnter__") ||
        ev.name === "SpanEnterEvent"
      ) {
        const v = ev.fields;
        // `worker_id` is absent on current producers. Keep it only for the
        // legacy task-correlation fallback and unmatched-span rendering.
        const workerId = v.worker_id != null ? Number(v.worker_id) : NaN;
        const rawTaskId = v[TOKIO_TASK_ID_FIELD] != null
          ? Number(v[TOKIO_TASK_ID_FIELD])
          : null;
        const taskId = rawTaskId != null && Number.isFinite(rawTaskId) && rawTaskId !== 0
          ? rawTaskId
          : null;
        const spanId = String(v.span_id);
        const parentSpanId = v.parent_span_id != null ? String(v.parent_span_id) : null;
        const spanName = v.span_name || "unknown";
        const fields = {};
        for (const [k, val] of Object.entries(v)) {
          if (!BASE_ENTER_FIELDS.has(k)) fields[k] = val;
        }

        // Guard: if this span already has an open enter (e.g. entered on a
        // different worker before exiting), skip to avoid losing the first enter.
        if (openEnters.has(spanId)) continue;

        openEnters.set(spanId, { timestamp: ev.timestamp, workerId, taskId });

        if (!spanMap.has(spanId)) {
          spanMap.set(spanId, { spanName, fields, parentSpanId, taskId, segments: [] });
        }
        spanMeta.set(spanId, { spanName, fields, parentSpanId });
      } else if (
        ev.name.startsWith("SpanExit:") ||
        ev.name.startsWith("SpanExit__") ||
        ev.name === "SpanExitEvent"
      ) {
        const v = ev.fields;
        const spanId = String(v.span_id);

        const enter = openEnters.get(spanId);
        if (enter) {
          openEnters.delete(spanId);
          const exitFields = {};
          for (const [k, val] of Object.entries(v)) {
            if (!BASE_EXIT_FIELDS.has(k)) exitFields[k] = val;
          }
          let rec = spanMap.get(spanId);
          if (!rec) {
            rec = { spanName: v.span_name || "unknown", fields: {}, parentSpanId: null, taskId: enter.taskId, segments: [] };
            spanMap.set(spanId, rec);
          }
          if (Object.keys(exitFields).length > 0) rec.fields = exitFields;
          // Retain the ENTER worker for old traces whose task id still needs the
          // poll-overlap fallback. Current traces reconstruct lanes from the
          // namespaced Tokio task ID.
          rec.segments.push({ start: enter.timestamp, end: ev.timestamp, workerId: enter.workerId });
        }
      } else if (ev.name.startsWith("SpanClose__") || ev.name === "SpanCloseEvent") {
        const spanId = String(ev.fields.span_id);
        openEnters.delete(spanId);
        finalizeSpan(spanId);
      }
    }

    // Finalize any spans still open at end of trace (no SpanClose seen)
    for (const [spanId] of spanMap) {
      finalizeSpan(spanId);
    }

    // Optional: index polls by owning task so we can reconstruct a span's
    // active segments from the task that ran it (see reconstructSpanSegments).
    const pollsByTask = workerSpans ? indexPollsByTask(workerSpans) : null;

    // Build allSpans
    const allSpans = [];
    for (const rec of closedSpans) {
      rec.segments.sort((a, b) => a.start - b.start);
      const start = rec.singleEventStart ?? rec.segments[0].start;
      const end = rec.singleEventEnd ?? rec.segments[rec.segments.length - 1].end;
      // Prefer a task id supplied directly by the producer. For legacy spans,
      // fall back to the poll covering the first segment at span start.
      const taskId = rec.taskId != null
        ? rec.taskId
        : pollsByTask
          ? resolveSpanTask(rec.segments[0], workerSpans)
          : null;
      // When we know the owning task, reconstruct active segments by
      // intersecting each on-wire segment with that task's polls. This turns a
      // coarse "entered across .await" span (one segment covering the whole
      // request) into the actual on-CPU polls, so idle gaps render and
      // activeNs reflects on-CPU time rather than span-open time. When we can't
      // resolve a task (no covering poll), keep the raw on-wire segments.
      const segments = rec.singleEventStart != null
        ? taskId != null && pollsByTask
          ? singleEventActiveSegments(start, end, pollsByTask.get(taskId))
          : []
        : taskId != null && pollsByTask
          ? reconstructSpanSegments(rec.segments, pollsByTask.get(taskId))
          : rec.segments;
      const activeNs = segments.reduce((sum, seg) => sum + (seg.end - seg.start), 0);
      allSpans.push({
        start, end,
        spanId: rec.spanId,
        spanName: rec.spanName,
        spanType: rec.spanType,
        fields: rec.fields,
        units: rec.units,
        parentSpanId: rec.parentSpanId,
        segments,
        activeNs,
        taskId,
      });
    }
    allSpans.sort((a, b) => a.start - b.start);

    // Unmatched: open enters with no segments
    const unmatchedSpans = [];
    for (const [spanId, enter] of openEnters) {
      unmatchedSpans.push({
        start: enter.timestamp,
        spanId,
        workerId: enter.workerId,
        spanName: spanMeta.get(spanId)?.spanName || "unknown",
        fields: spanMeta.get(spanId)?.fields || {},
        parentSpanId: spanMeta.get(spanId)?.parentSpanId ?? null,
      });
    }
    unmatchedSpans.sort((a, b) => a.start - b.start);

    // Compute depth via parent chain
    const depthCache = new Map();
    function getDepth(spanId, seen) {
      if (spanId == null) return -1;
      if (depthCache.has(spanId)) return depthCache.get(spanId);
      if (seen && seen.has(spanId)) { depthCache.set(spanId, 0); return 0; }
      const meta = spanMeta.get(spanId);
      if (!meta) { depthCache.set(spanId, 0); return 0; }
      const visited = seen || new Set();
      visited.add(spanId);
      const d = getDepth(meta.parentSpanId, visited) + 1;
      depthCache.set(spanId, d);
      return d;
    }
    let maxDepth = 0;
    for (const s of allSpans) {
      s.depth = getDepth(s.spanId);
      if (s.depth > maxDepth) maxDepth = s.depth;
    }

    // Build parent → children index.  Roots (parent == null) are stored under the null key.
    // Every closed span contributes exactly one entry to its parent's bucket; childless
    // spans have no bucket at all (callers must treat a missing key as empty).
    const childrenByParent = new Map();
    const addChild = (parentKey, childId) => {
      let arr = childrenByParent.get(parentKey);
      if (!arr) { arr = []; childrenByParent.set(parentKey, arr); }
      arr.push(childId);
    };
    for (const s of allSpans) {
      addChild(s.parentSpanId ?? null, s.spanId);
    }

    return { allSpans, spanMeta, maxDepth, unmatchedSpans, childrenByParent };
  }

  /**
   * Collect a set of span IDs containing the given seeds plus all their descendants.
   * Cycle-safe.
   * @param {string[]} seedIds
   * @param {Map<string|null, string[]>} childrenByParent
   * @returns {Set<string>}
   */
  function collectDescendants(seedIds, childrenByParent) {
    const result = new Set();
    const stack = [...seedIds];
    while (stack.length > 0) {
      const id = stack.pop();
      if (result.has(id)) continue;
      result.add(id);
      const children = childrenByParent.get(id);
      if (children) {
        for (const c of children) stack.push(c);
      }
    }
    return result;
  }

  /**
   * Select which spans to render based on focus state.
   * - No focus: return only root-like spans (parentSpanId is null or parent not in allSpans).
   * - Focused: return the focused span + all its descendants.
   * @param {{ allSpans: Array, focusedSpanId: string|null, childrenByParent: Map }} opts
   * @returns {Array}
   */
  function selectSpanRenderSet({ allSpans, focusedSpanId, childrenByParent }) {
    if (focusedSpanId != null) {
      const ids = collectDescendants([focusedSpanId], childrenByParent);
      return allSpans.filter(s => ids.has(s.spanId));
    }
    // Root view: spans whose parent is null or whose parent is not in the dataset
    const allIds = new Set(allSpans.map(s => s.spanId));
    return allSpans.filter(s => s.parentSpanId == null || !allIds.has(s.parentSpanId));
  }

  /**
   * Spans actively executing on the event's worker at its timestamp, outermost
   * first — the nested enclosing stack. Enclosure is per-worker: time overlap
   * alone does not enclose. A span's [start, end] is the min/max across all of
   * its per-worker segments, so the envelope of a span polled on another worker
   * can span the event without ever executing on it. Matching the actual
   * per-worker `segments` avoids that, and on a single worker entered spans are
   * strictly nested, so the matches form the enclosing chain directly. Events
   * with no worker context (e.g. process-wide resource samples from the flush
   * thread, or custom events that do not set worker_id) are enclosed by nothing
   * and return [].
   * @param {Array} allSpans spans from buildSpanData (each with `segments` and `depth`)
   * @param {{timestamp: number, fields: Object}} ev
   * @returns {Array} enclosing spans, outermost (lowest depth) first
   */
  function enclosingSpans(allSpans, ev) {
    const f = (ev && ev.fields) || {};
    if (f.worker_id == null) return [];
    
    const wid = Number(f.worker_id);
    if (!Number.isFinite(wid)) return [];

    const ts = ev.timestamp;
    return allSpans
      .filter(s => s.segments.some(
        seg => seg.workerId === wid && seg.start <= ts && seg.end >= ts))
      .sort((a, b) => (a.depth - b.depth) || (a.start - b.start));
  }

  /**
   * Compute span panel layout with duration-based y and pixel-grid clustering.
   * @param {{ spans: Array, viewStart: number, viewEnd: number, drawW: number, panelH: number, clusterXPx: number, barH: number }} opts
   * @returns {{ buckets: Array<{spans: Array, representative: Object, x1: number, x2: number, y: number, h: number}> }}
   */
  function computeSpanLayout({ spans, viewStart, viewEnd, drawW, panelH, clusterXPx, barH }) {
    if (spans.length === 0) return { buckets: [], minDur: 0, maxDur: 0 };
    if (viewEnd === viewStart) return { buckets: [], minDur: 0, maxDur: 0 };

    const PAD_TOP = 2;
    const PAD_BOT = 2;
    const usableH = panelH - PAD_TOP - PAD_BOT - barH;

    // Compute duration for each span and find min/max log-duration
    const durations = spans.map(s => s.end - s.start);
    let minLog = Infinity, maxLog = -Infinity;
    const logs = durations.map(d => {
      const l = Math.log(Math.max(d, 1));
      if (l < minLog) minLog = l;
      if (l > maxLog) maxLog = l;
      return l;
    });
    const logRange = maxLog - minLog || 1;

    const nsToX = (ns) => ((ns - viewStart) / (viewEnd - viewStart)) * drawW;

    // Assign each span a y based on log-duration (longer → smaller y → higher)
    // and an x midpoint, then bucket by pixel grid.
    const grid = new Map(); // "cellX,cellY" → {spans[], bestIdx}
    for (let i = 0; i < spans.length; i++) {
      const s = spans[i];
      const normDur = (logs[i] - minLog) / logRange; // 0 = shortest, 1 = longest
      const y = PAD_TOP + (1 - normDur) * usableH;
      const xMid = nsToX((s.start + s.end) / 2);

      const cellX = Math.floor(xMid / clusterXPx);
      const cellY = Math.floor(y / (barH + 1));
      const key = cellX + "," + cellY;

      let cell = grid.get(key);
      if (!cell) {
        cell = { spans: [], bestIdx: i, y, xMin: xMid, xMax: xMid };
        grid.set(key, cell);
      }
      cell.spans.push(s);
      // Track representative as the longest span
      if (durations[i] > durations[cell.bestIdx]) cell.bestIdx = i;
      // Track x extent for drawing
      const x1 = nsToX(s.start);
      const x2 = nsToX(s.end);
      if (x1 < cell.xMin) cell.xMin = x1;
      if (x2 > cell.xMax) cell.xMax = x2;
    }

    // Convert grid cells to buckets
    const buckets = [];
    for (const cell of grid.values()) {
      const rep = spans[cell.bestIdx] || cell.spans[0];
      const repX1 = Math.max(0, nsToX(rep.start));
      const repX2 = Math.min(drawW, nsToX(rep.end));
      buckets.push({
        spans: cell.spans,
        representative: rep,
        x1: repX1,
        x2: repX2,
        y: cell.y,
        h: barH,
      });
    }

    return { buckets, minDur: Math.exp(minLog), maxDur: Math.exp(maxLog) };
  }

  /**
   * Analyze memory allocation and free events, including per-task attribution.
   *
   * ## Sampling rate → actual allocation conversion
   *
   * dial9 uses Poisson (geometric) byte sampling with mean gap `R`
   * (`sampleRateBytes`). An allocation of size `s` is sampled with probability:
   *
   *   P(sampled | size=s) = 1 - exp(-s / R)
   *
   * The unbiased per-sample weight (inverse probability) is:
   *
   *   **weight(s) = s / (1 - exp(-s / R))**
   *
   * Intuition:
   * - s << R: weight ≈ R  (small allocs rarely sampled; each represents ~R bytes)
   * - s >> R: weight ≈ s  (large allocs almost always sampled; represent themselves)
   * - s = R: weight ≈ 1.58R
   *
   * The estimated total allocation volume is Σ weight(s_i) over all samples.
   *
   * Default sampleRateBytes is 524288 (512 KiB).
   *
   * @param {Array<{timestamp: number, tid: number, size: number, addr: string, callchain: string[]}>} allocEvents
   * @param {Array<{timestamp: number, tid: number, addr: string, size: number, allocTimestampNs: number}>} freeEvents
   * @param {Object} [opts] - Optional parameters for per-task attribution
   * @param {Array} [opts.events] - Parsed trace events (PollStart/PollEnd with workerId+taskId)
   * @param {Map<number,number>} [opts.tidToWorker] - tid → workerId mapping from park/unpark events
   * @param {number} [opts.sampleRateBytes] - Mean bytes between samples (default 524288)
   * @param {Array<{timestamp: number, droppedAllocs: number, droppedFrees: number}>} [opts.memoryOverflows] - Ring buffer overflow events
   * @returns {{ topSites: Array<{callchain: string[], totalBytes: number, count: number, estimatedBytes: number}>,
   *             leaks: Array<{callchain: string[], size: number, timestamp: number, addr: string}>,
   *             perTask: Map<number, {sampledBytes: number, count: number, estimatedBytes: number}>,
   *             sampleRateBytes: number,
   *             summary: {totalAllocBytes: number, totalAllocCount: number, totalFreeCount: number, leakedBytes: number, leakedCount: number, estimatedTotalBytes: number} }}
   */
  function analyzeAllocations(allocEvents, freeEvents, opts) {
    const sampleRateBytes = (opts && opts.sampleRateBytes) || 524288;
    if (!allocEvents || !freeEvents) {
      return { topSites: [], leaks: [], perTask: new Map(), sampleRateBytes, summary: { totalAllocBytes: 0, totalAllocCount: 0, totalFreeCount: 0, leakedBytes: 0, leakedCount: 0, estimatedTotalBytes: 0, totalDroppedAllocs: 0, totalDroppedFrees: 0 } };
    }

    /** Unbiased weight for a sampled allocation of size s with rate R. */
    function allocWeight(s) {
      if (s <= 0) return 0;
      const ratio = s / sampleRateBytes;
      // For very large ratios, 1-exp(-ratio) ≈ 1, so weight ≈ s
      if (ratio > 50) return s;
      return s / (1 - Math.exp(-ratio));
    }

    const freedAddrs = new Set(freeEvents.map(f => f.addr + ":" + f.allocTimestampNs));

    // Top allocation sites by callchain
    const siteMap = new Map(); // callchain key → {callchain, totalBytes, count, estimatedBytes}
    for (const a of allocEvents) {
      const key = a.callchain.join(";");
      let site = siteMap.get(key);
      if (!site) { site = { callchain: a.callchain, totalBytes: 0, count: 0, estimatedBytes: 0 }; siteMap.set(key, site); }
      site.totalBytes += a.size;
      site.count++;
      site.estimatedBytes += allocWeight(a.size);
    }
    const topSites = [...siteMap.values()].sort((a, b) => b.estimatedBytes - a.estimatedBytes).slice(0, 10);

    // Leaks: allocs with no matching free
    const leaks = [];
    let leakedBytes = 0;
    for (const a of allocEvents) {
      if (!freedAddrs.has(a.addr + ":" + a.timestamp)) {
        leaks.push({ callchain: a.callchain, size: a.size, timestamp: a.timestamp, addr: a.addr });
        leakedBytes += a.size;
      }
    }

    const totalAllocBytes = allocEvents.reduce((sum, a) => sum + a.size, 0);
    const estimatedTotalBytes = allocEvents.reduce((sum, a) => sum + allocWeight(a.size), 0);

    // Per-task attribution via tid → workerId → taskId at timestamp
    const perTask = new Map(); // taskId → {sampledBytes, count, estimatedBytes}
    const events = opts && opts.events;
    const tidToWorker = opts && opts.tidToWorker;
    if (events && tidToWorker && allocEvents.length > 0) {
      // Build per-worker poll timeline: sorted list of {start, taskId}
      const workerPolls = new Map(); // workerId → [{start, taskId}] (sorted by start)
      for (let i = 0; i < events.length; i++) {
        const e = events[i];
        if (e.eventType === 0 && e.taskId) { // PollStart
          let arr = workerPolls.get(e.workerId);
          if (!arr) { arr = []; workerPolls.set(e.workerId, arr); }
          arr.push({ start: e.timestamp, taskId: e.taskId });
        }
      }

      // For each alloc, find which task was being polled on that worker at that time
      for (const a of allocEvents) {
        const workerId = tidToWorker.get(a.tid);
        if (workerId == null) continue; // non-worker thread allocation
        const polls = workerPolls.get(workerId);
        if (!polls || polls.length === 0) continue;

        // Binary search for the last PollStart with start <= a.timestamp
        let lo = 0, hi = polls.length - 1, best = -1;
        while (lo <= hi) {
          const mid = (lo + hi) >>> 1;
          if (polls[mid].start <= a.timestamp) { best = mid; lo = mid + 1; }
          else { hi = mid - 1; }
        }
        if (best < 0) continue;
        const taskId = polls[best].taskId;

        let entry = perTask.get(taskId);
        if (!entry) { entry = { sampledBytes: 0, count: 0, estimatedBytes: 0 }; perTask.set(taskId, entry); }
        entry.sampledBytes += a.size;
        entry.count++;
        entry.estimatedBytes += allocWeight(a.size);
      }
    }

    const overflows = (opts && opts.memoryOverflows) || [];
    const totalDroppedAllocs = overflows.reduce((sum, o) => sum + o.droppedAllocs, 0);
    const totalDroppedFrees = overflows.reduce((sum, o) => sum + o.droppedFrees, 0);

    return {
      topSites,
      leaks,
      perTask,
      sampleRateBytes,
      summary: {
        totalAllocBytes,
        totalAllocCount: allocEvents.length,
        totalFreeCount: freeEvents.length,
        leakedBytes,
        leakedCount: leaks.length,
        estimatedTotalBytes: Math.round(estimatedTotalBytes),
        totalDroppedAllocs,
        totalDroppedFrees,
      },
    };
  }

  // ───────────────────────────────────────────────────────────────────
  // Runtime grouping
  //
  // A trace may contain workers from several Tokio runtimes. Named runtimes
  // are described on the wire by `runtime.<name>` segment-metadata entries
  // (parsed into `runtimeWorkers: Map<name, [workerId, ...]>`). The default
  // ("main") runtime is NOT named — its workers carry no metadata — so we
  // infer it as the block of present workers that no named runtime claims.
  //
  // Returns an ordered list of groups: [{ name, workerIds, inferred }],
  // sorted by lowest worker id (so the inferred main block, which is
  // allocated first, naturally leads). Only workers that actually appear in
  // `workerIds` are placed into groups, so the grouping always matches the
  // lanes the viewer renders.
  function computeRuntimeGroups(workerIds, runtimeWorkers) {
    const present = new Set(workerIds);
    // worker id -> named runtime that claims it (first claim wins; runtimes
    // own disjoint, contiguous id blocks so collisions shouldn't occur).
    const claimedBy = new Map();
    const namedNames = new Set();
    if (runtimeWorkers) {
      for (const [name, ids] of runtimeWorkers) {
        namedNames.add(name);
        for (const id of ids) {
          if (present.has(id) && !claimedBy.has(id)) claimedBy.set(id, name);
        }
      }
    }

    // The inferred default runtime. Avoid colliding with an explicit
    // runtime that happens to be named "main".
    let mainName = "main";
    if (namedNames.has(mainName)) mainName = "main (untracked)";

    const byName = new Map(); // name -> [workerId, ...]
    for (const w of workerIds) {
      const name = claimedBy.get(w) ?? mainName;
      if (!byName.has(name)) byName.set(name, []);
      byName.get(name).push(w);
    }

    const groups = [];
    for (const [name, ids] of byName) {
      ids.sort((a, b) => a - b);
      // `mainName` is chosen to avoid `namedNames`, so the inferred default
      // runtime is exactly the bucket whose name equals `mainName`.
      groups.push({ name, workerIds: ids, inferred: name === mainName });
    }
    // Order groups by their lowest worker id for a stable, intuitive layout.
    groups.sort((a, b) => a.workerIds[0] - b.workerIds[0]);
    return groups;
  }

  // Build the data backing the flamegraph's runtime filter from CPU samples
  // and the trace's runtime.<name> metadata. Returns:
  //   { workerRuntime: Map<workerId, runtimeName>,
  //     options: [{ name, inferred, sampleCount }] }   // one per runtime
  // `options` is empty when the trace has a single runtime (or no runtime
  // metadata), signalling the caller to hide the filter. Off-worker samples
  // (workerId === offWorkerId, default 255) carry no runtime and are excluded
  // from both the worker set and the per-runtime counts.
  function buildRuntimeFilterData(samples, runtimeWorkers, offWorkerId) {
    const off = offWorkerId == null ? 255 : offWorkerId;
    const empty = { workerRuntime: new Map(), options: [] };
    if (!runtimeWorkers) return empty;

    const presentWorkers = new Set();
    for (const s of samples) {
      if (s.workerId !== off) presentWorkers.add(s.workerId);
    }
    const groups = computeRuntimeGroups([...presentWorkers], runtimeWorkers);
    if (groups.length <= 1) return empty; // single runtime: nothing to filter

    const workerRuntime = new Map();
    const counts = new Map();
    for (const g of groups) {
      for (const w of g.workerIds) workerRuntime.set(w, g.name);
      counts.set(g.name, 0);
    }
    for (const s of samples) {
      const rt = workerRuntime.get(s.workerId);
      if (rt != null) counts.set(rt, counts.get(rt) + 1);
    }
    const options = groups.map((g) => ({
      name: g.name,
      inferred: g.inferred,
      sampleCount: counts.get(g.name),
    }));
    return { workerRuntime, options };
  }

  // Export for both browser and Node.js
  const analysisExports = {
    buildWorkerSpans,
    activeTaskSeries,
    globalQueueSeries,
    sumActiveTasksByCycle,
    sumGlobalQueueByCycle,
    computeRuntimeGroups,
    buildRuntimeFilterData,
    attachCpuSamples,
    buildActiveTaskTimeline,
    computeSchedulingDelays,
    computePollWakes,
    filterPointsOfInterest,
    DEFAULT_SPAWN_DELAY_THRESHOLD_US,
    POI_DEFAULT_WORST_N,
    flamegraphColor,
    buildFlamegraphTreeFromApi,
    buildFlamegraphTree,
    flattenFlamegraph,
    buildFgData,
    getTraceTimeRange,
    hasCpuProfileSamples,
    buildProcessCpuUsageSeries,
    buildSpanData,
    indexPollsByTask,
    resolveSpanTask,
    reconstructSpanSegments,
    collectDescendants,
    selectSpanRenderSet,
    enclosingSpans,
    computeSpanLayout,
    analyzeAllocations,
    pollHeatmapColor,
    pollHeatmapColorQuantized,
    makeBarCoalescer,
    pixelDownsampleSpans,
    pixelCoverage,
  };

  if (typeof module !== "undefined" && module.exports) {
    module.exports = analysisExports;
  } else {
    exports.TraceAnalysis = analysisExports;
  }
})(typeof exports === "undefined" ? this : exports);
