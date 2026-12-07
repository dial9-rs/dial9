// The red-flags overview model: pure and Node-testable. It splits the
// detectors' summary into RANKED detectors (whose worst value is a duration a
// task or worker could not make progress, so they compare in one unit) and
// COUNTED ones (predicate detectors, whose count describes the trace's
// instrumentation rather than a problem), and orders the ranked ones worst
// first.

import type { RedFlag } from "./poi.js";

/** A ranked detector with a known worst duration. */
export interface RankedFlag extends RedFlag {
  worstNs: number;
}

export interface RedFlagsOverview {
  /** Ranked detectors, worst first. */
  ranked: RankedFlag[];
  /** Predicate detectors (counts), plus any without a worst value, in
   *  detector order. */
  counted: RedFlag[];
}

/** Whether a flag is ranked by its worst duration (else it is a count). */
export const isRanked = (f: RedFlag): f is RankedFlag => !f.counted && f.worstNs !== null;

export function redFlagsOverview(summary: readonly RedFlag[]): RedFlagsOverview {
  const ranked = summary.filter(isRanked).sort((a, b) => b.worstNs - a.worstNs);
  // Everything else, so every flag lands in exactly one list.
  const counted = summary.filter((f) => !isRanked(f));
  return { ranked, counted };
}

export type SeverityTier = "high" | "elevated" | "low";

/**
 * How alarming a stall is. Tokio's guidance is that a task should reach an
 * await within 10-100us; a stall of a millisecond is visible in tail latency,
 * and ten milliseconds is an outage-class pause for a request path.
 */
export function severityTier(ns: number): SeverityTier {
  if (ns >= 10_000_000) return "high";
  if (ns >= 1_000_000) return "elevated";
  return "low";
}

/** The log axis the stall bars share: 1us to 1s. */
const STALL_AXIS_MIN_NS = 1_000;
const STALL_AXIS_MAX_NS = 1_000_000_000;

/** Position (0..1) of a duration on the shared log axis, clamped. */
export function stallAxisPosition(ns: number): number {
  if (!(ns > STALL_AXIS_MIN_NS)) return 0;
  const p = Math.log10(ns / STALL_AXIS_MIN_NS) / Math.log10(STALL_AXIS_MAX_NS / STALL_AXIS_MIN_NS);
  return Math.min(1, p);
}

/** Labelled gridlines on the stall axis. */
export const STALL_AXIS_TICKS: readonly { ns: number; label: string }[] = [
  { ns: 100_000, label: "100µs" },
  { ns: 1_000_000, label: "1ms" },
  { ns: 10_000_000, label: "10ms" },
  { ns: 100_000_000, label: "100ms" },
];
