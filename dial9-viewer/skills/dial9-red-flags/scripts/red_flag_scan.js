#!/usr/bin/env node
// Red flag scan for dial9 traces — surfaces common Tokio runtime problems.
// Usage: node red_flag_scan.js <trace.bin or directory>
"use strict";

const fs = require('fs');
const path = require('path');

// The shared trace libraries ship inside the toolkit skill, whose installed
// directory name belongs to the installer (Symposium suffixes a hash on a
// collision), so the toolkit is located by content, never by name.
const TOOLKIT_FILES = ['trace_parser.js', 'trace_analysis.js', 'decode.js'];

function* toolkitCandidates() {
  yield __dirname;
  const skillsRoot = path.resolve(__dirname, '..', '..');
  let siblings = [];
  try { siblings = fs.readdirSync(skillsRoot).sort(); } catch { /* no skills root above this script */ }
  for (const entry of siblings) yield path.join(skillsRoot, entry, 'scripts');
  yield path.resolve(__dirname, '..', '..', '..', 'ui');
}

function findToolkitDir() {
  const searched = [];
  const found = [];
  const libraries = new Set();
  for (const dir of toolkitCandidates()) {
    if (searched.includes(dir) || found.includes(dir)) continue;
    if (!TOOLKIT_FILES.every(f => fs.existsSync(path.join(dir, f)))) {
      searched.push(dir);
      continue;
    }
    // One library reached by two routes is not a conflict: a checkout symlinks
    // the toolkit's scripts/ at ui/, so both qualify and resolve to one file.
    const first = path.join(dir, TOOLKIT_FILES[0]);
    let library;
    try { library = fs.realpathSync(first); } catch { library = first; }
    if (libraries.has(library)) continue;
    libraries.add(library);
    found.push(dir);
  }
  if (found.length > 1) {
    // Copies can be different versions. Choosing one silently would surface as
    // a decode failure deep in the parser rather than as a resolution problem.
    console.warn(
      `warning: ${found.length} dial9 toolkit copies found, using ${found[0]}\n  also: ` +
      found.slice(1).join('\n  also: ') +
      '\n  They may be different versions. Remove the ones you do not want.'
    );
  }
  if (found.length > 0) return found[0];
  throw new Error(
    `cannot find the dial9 toolkit scripts (${TOOLKIT_FILES.join(', ')}). Searched:\n  ` +
    searched.join('\n  ') +
    '\nInstall the dial9-toolkit skill alongside this one, or run from a dial9 checkout.'
  );
}

const TOOLKIT_DIR = findToolkitDir();
function resolve(name) { return path.join(TOOLKIT_DIR, name); }

const { parseTrace, EVENT_TYPES, deduplicateSamples } = require(resolve('trace_parser.js'));
const { activeTaskSeries, buildWorkerSpans, attachCpuSamples, buildActiveTaskTimeline,
        computeSchedulingDelays, buildSpanData, globalQueueSeries } = require(resolve('trace_analysis.js'));

/** How many offending polls each severity tier names before rolling the rest
 *  into a single count line. */
const LONG_POLL_REPORT_LIMIT = 5;

/** Check 7, over the CPU time of each worker's active periods. */
function cpuContentionChecks(trace, workerIds, workerSpans) {
  // An active period's CPU ratio comes from the thread CPU time on its unpark
  // and park events. A worker whose events carry none has every ratio at 0.
  const timed = new Set();
  for (const e of trace.events) {
    if ((e.eventType === EVENT_TYPES.WorkerPark || e.eventType === EVENT_TYPES.WorkerUnpark) && e.cpuTime > 0) {
      timed.add(e.workerId);
    }
  }
  const findings = [];
  let untimed = 0;
  for (const w of workerIds) {
    // A period cut by a trace edge has no ratio to check.
    const actives = workerSpans[w].actives.filter(a => a.ratio != null);
    if (actives.length > 10) {
      if (!timed.has(w)) { untimed++; continue; }
      const lowRatio = actives.filter(a => a.ratio < 0.5 && (a.end - a.start) > 1e6);
      if (lowRatio.length > actives.length * 0.1) {
        const avgRatio = lowRatio.reduce((s, a) => s + a.ratio, 0) / lowRatio.length;
        findings.push({
          severity: 'warning',
          check: 'cpu-contention',
          message: `Worker ${w}: ${lowRatio.length}/${actives.length} active periods have CPU ratio < 0.5 (avg ${avgRatio.toFixed(2)}) — kernel is descheduling this worker`,
        });
      }
    }
  }
  // Say so, or "no red flags" would read as "no contention".
  if (untimed > 0) {
    findings.push({
      severity: 'info',
      check: 'cpu-contention',
      message: `Not checked for ${untimed} worker(s): their park/unpark events carry no thread CPU time (only Linux and Android record it)`,
    });
  }
  return findings;
}

/** Checks 9-11, over the spans the tracing layer recorded. */
function spanChecks(trace, workerIds, workerSpans) {
  const findings = [];
  // The worker spans let buildSpanData place each span on the workers whose
  // polls ran it. Without them, spans from current producers carry no worker.
  const spanResult = buildSpanData(trace.customEvents, workerSpans, trace.tidBindings, trace.blockInPlaceGaps);
  const { allSpans } = spanResult;
  // Check 9 counts enter/exit pairs, which single-event spans (`spanType` set) are not.
  const spansByWorker = {}; // sorted by start, like allSpans
  for (const s of allSpans) {
    if (s.spanType != null) continue;
    for (const w of new Set(s.segments.map(seg => seg.workerId))) (spansByWorker[w] ??= []).push(s);
  }

  // 9. Many spans per poll
  for (const w of workerIds) {
    const wSpans = spansByWorker[w] || [];
    for (const p of workerSpans[w].polls) {
      // Spans nest, so `end` is not sorted: search on `start`.
      let lo = 0, hi = wSpans.length;
      while (lo < hi) { const mid = (lo + hi) >> 1; if (wSpans[mid].start < p.start) lo = mid + 1; else hi = mid; }
      let count = 0;
      for (let i = lo; i < wSpans.length && wSpans[i].start <= p.end; i++) {
        if (wSpans[i].end <= p.end) count++;
      }
      if (count > 20) {
        findings.push({ severity: 'warning', check: 'many-spans-per-poll', message: `Worker ${w}: poll with ${count} spans (${((p.end - p.start) / 1e6).toFixed(2)}ms)` });
      }
    }
  }

  // 10. Span duration outliers
  const byName = {};
  for (const s of allSpans) (byName[s.spanName] ??= []).push(s.end - s.start);
  for (const [name, durations] of Object.entries(byName)) {
    if (durations.length < 10) continue;
    durations.sort((a, b) => a - b);
    const p50 = durations[Math.floor(durations.length * 0.5)];
    const threshold = p50 * 10;
    const outliers = durations.filter(d => d > threshold).length;
    if (outliers > 0) {
      findings.push({ severity: 'info', check: 'span-duration-outlier', message: `${name}: ${outliers} spans >10x P50 (P50=${(p50 / 1e3).toFixed(1)}µs, threshold=${(threshold / 1e3).toFixed(1)}µs)` });
    }
  }

  // 11. Unmatched span enters
  if (spanResult.unmatchedSpans && spanResult.unmatchedSpans.length > 0) {
    const unmatched = spanResult.unmatchedSpans;
    const byName = {};
    for (const s of unmatched) (byName[s.spanName] ??= []).push(s);
    const summary = Object.entries(byName).map(([n, arr]) => `${n}(${arr.length})`).join(', ');
    findings.push({ severity: 'info', check: 'unmatched-spans', message: `${unmatched.length} spans with enter but no exit: ${summary}` });
  }
  return findings;
}

async function redFlagScan(tracePath) {
  for await (const trace of parseTrace(tracePath)) {
    const workerIds = [...new Set(
      trace.events.filter(e => e.eventType !== EVENT_TYPES.QueueSample && e.eventType !== EVENT_TYPES.WakeEvent)
        .map(e => e.workerId)
    )].sort((a, b) => a - b);
    const maxTs = trace.maxTs;
    const minTs = trace.minTs;
    const durationMs = (maxTs - minTs) / 1e6;
    const spans = buildWorkerSpans(trace.events, workerIds, maxTs, trace.blockInPlaceGaps);
    attachCpuSamples(trace.cpuSamples, spans.workerSpans);
    const taskTimeline = buildActiveTaskTimeline(trace.taskSpawnTimes, trace.taskTerminateTimes);
    const activeTaskSamples = activeTaskSeries(trace, taskTimeline);
    const schedDelays = computeSchedulingDelays(spans.workerSpans, workerIds, spans.wakesByTask);

    const findings = [];

    // 0. Incomplete file. 
    // Qualifies everything below it: a file sealed without fully draining 
    // thread-local buffers is missing events, and the one after it
    // holds events that belong to its predecessor.
    if (trace.incompleteFiles > 0) {
      findings.push({
        severity: 'warning',
        check: 'incomplete-file',
        message: `This file lost buffered events when it was sealed, or inherited them from the file before it. Counts and durations below are understated. Raise max_file_size or shorten rotation_period so files rotate on the clock instead of on size.`,
      });
    }

    // 1. Long polls (blocking the runtime)
    //
    // The tiers are the pass/fail signal and stay: "no long-poll finding" means
    // a healthy runtime, which a pure worst-N ranking could never say. What is
    // ranked is which offenders get REPORTED - a busy trace can cross 10ms
    // thousands of times, and one finding per poll drowns the scan rather than
    // informing it. Each tier reports its worst LONG_POLL_REPORT_LIMIT plus a
    // rollup naming the true count.
    const longPollTiers = [
      { severity: 'critical', floorMs: 50, hits: [] },
      { severity: 'warning', floorMs: 10, hits: [] },
    ];
    for (const w of workerIds) {
      for (const p of spans.workerSpans[w].polls) {
        const durMs = (p.end - p.start) / 1e6;
        const tier = longPollTiers.find(t => durMs > t.floorMs);
        if (tier) tier.hits.push({ durMs, worker: w, poll: p });
      }
    }
    for (const tier of longPollTiers) {
      if (tier.hits.length === 0) continue;
      tier.hits.sort((a, b) => b.durMs - a.durMs);
      for (const h of tier.hits.slice(0, LONG_POLL_REPORT_LIMIT)) {
        findings.push({
          severity: tier.severity,
          check: 'long-poll',
          message: `Poll of ${h.durMs.toFixed(1)}ms on worker ${h.worker} at ${((h.poll.start - minTs) / 1e6).toFixed(1)}ms (task ${h.poll.taskId}, spawn: ${h.poll.spawnLoc})`,
        });
      }
      const hidden = tier.hits.length - LONG_POLL_REPORT_LIMIT;
      if (hidden > 0) {
        findings.push({
          severity: tier.severity,
          check: 'long-poll',
          message: `... and ${hidden} more poll(s) over ${tier.floorMs}ms (${tier.hits.length} total, worst ${tier.hits[0].durMs.toFixed(1)}ms)`,
        });
      }
    }

    // 2. Task leak detection
    const samples = activeTaskSamples;
    if (samples.length > 10) {
      const first = samples[0].count;
      const last = samples[samples.length - 1].count;
      const peak = samples.reduce((m, s) => Math.max(m, s.count), -Infinity);
      if (last > first * 2 && last === peak) {
        findings.push({
          severity: 'warning',
          check: 'task-leak',
          message: `Active task count grew from ${first} to ${last} (peak ${peak}) — possible task leak`,
        });
      }
    }

    // 3. High scheduling delays
    const highDelays = schedDelays.filter(d => d.delay > 5e6);
    if (highDelays.length > 0) {
      const worst = highDelays.reduce((m, d) => Math.max(m, d.delay), -Infinity);
      findings.push({
        severity: worst > 50e6 ? 'critical' : 'warning',
        check: 'sched-delay',
        message: `${highDelays.length} scheduling delays > 5ms (worst: ${(worst / 1e6).toFixed(1)}ms) — tasks waiting for busy workers`,
      });
    }

    // 4. Blocking calls via scheduling samples
    const schedSamples = trace.cpuSamples.filter(s => s.source === 1);
    if (schedSamples.length > 0) {
      const groups = deduplicateSamples(schedSamples, trace.callframeSymbols);
      const topBlocker = groups[0];
      if (topBlocker && topBlocker.count > 5) {
        findings.push({
          severity: 'warning',
          check: 'blocking-calls',
          message: `${schedSamples.length} off-CPU samples detected. Top blocker: "${topBlocker.leaf}" (${topBlocker.count} samples)`,
        });
      }
    }

    // 5. Global queue buildup
    const queueSamples = globalQueueSeries(trace, spans);
    const highQueue = queueSamples.filter(s => s.global > 100);
    if (highQueue.length > 0) {
      const maxQueue = queueSamples.reduce((m, s) => Math.max(m, s.global), -Infinity);
      findings.push({
        severity: maxQueue > 1000 ? 'critical' : 'warning',
        check: 'queue-depth',
        message: `Global queue reached ${maxQueue} (${highQueue.length} samples > 100) — runtime is overloaded`,
      });
    }

    // 6. Worker imbalance
    if (workerIds.length > 1) {
      const pollCounts = workerIds.map(w => spans.workerSpans[w].polls.length);
      const max = pollCounts.reduce((m, c) => Math.max(m, c), -Infinity);
      const min = pollCounts.reduce((m, c) => Math.min(m, c), Infinity);
      if (max > min * 3 && min > 0) {
        findings.push({
          severity: 'info',
          check: 'worker-imbalance',
          message: `Worker poll imbalance: ${min}–${max} polls across workers (${(max/min).toFixed(1)}x ratio)`,
        });
      }
    }

    // 7. Low CPU utilization during active periods
    for (const f of cpuContentionChecks(trace, workerIds, spans.workerSpans)) findings.push(f);

    // 8. Kernel scheduling wait on unpark
    for (const w of workerIds) {
      const highSchedWait = spans.workerSpans[w].parks.filter(p => p.schedWait > 1e6);
      if (highSchedWait.length > 0) {
        const worst = highSchedWait.reduce((m, p) => Math.max(m, p.schedWait), -Infinity);
        findings.push({
          severity: worst > 10e6 ? 'warning' : 'info',
          check: 'kernel-sched-wait',
          message: `Worker ${w}: ${highSchedWait.length} unparks with kernel sched wait > 1ms (worst: ${(worst / 1e6).toFixed(1)}ms)`,
        });
      }
    }

    // Span-based checks (require tracing layer)
    if (trace.customEvents && trace.customEvents.length > 0) {
      for (const f of spanChecks(trace, workerIds, spans.workerSpans)) findings.push(f);
    }

    // Print findings
    console.log(`\n=== Red Flag Scan: ${tracePath} ===`);
    console.log(`Duration: ${durationMs.toFixed(1)}ms, ${workerIds.length} workers, ${trace.events.length} events\n`);

    if (findings.length === 0) {
      console.log('✅ No red flags found');
    } else {
      const icons = { critical: '🔴', warning: '🟡', info: 'ℹ️' };
      const sorted = findings.sort((a, b) => {
        const order = { critical: 0, warning: 1, info: 2 };
        return order[a.severity] - order[b.severity];
      });
      for (const f of sorted) {
        console.log(`${icons[f.severity]} [${f.check}] ${f.message}`);
      }
      console.log(`\n${findings.filter(f => f.severity === 'critical').length} critical, ${findings.filter(f => f.severity === 'warning').length} warnings, ${findings.filter(f => f.severity === 'info').length} info`);
    }
  }
}

if (require.main === module) {
  redFlagScan(process.argv[2] || 'trace.bin').catch(err => { console.error(err); process.exit(1); });
}

module.exports = { redFlagScan, spanChecks, cpuContentionChecks };
