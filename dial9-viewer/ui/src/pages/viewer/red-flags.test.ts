// Tests for the red-flags overview model behind the toolbar's red-flags
// control: which detectors are ranked, their worst-first order, and the
// severity tiers and log axis the panel draws them on.

import { describe, expect, it } from "vitest";
import type { RedFlag } from "./poi.js";
import {
  redFlagsOverview,
  severityTier,
  stallAxisPosition,
  STALL_AXIS_TICKS,
} from "./red-flags.js";

const ranked = (type: RedFlag["type"], worstNs: number | null): RedFlag => ({
  type,
  counted: false,
  count: 100,
  worstNs,
});
const counted = (type: RedFlag["type"], count: number): RedFlag => ({
  type,
  counted: true,
  count,
  worstNs: 5_000,
});

describe("redFlagsOverview", () => {
  it("orders ranked detectors worst first, whatever the detector order", () => {
    const { ranked: rankedFlags } = redFlagsOverview([
      ranked("sched", 3_130_000),
      ranked("long-poll", 22_800_000),
      ranked("wake-delay", 4_580_000),
      ranked("spawn-delay", 4_660_000),
    ]);
    expect(rankedFlags.map((s) => s.type)).toEqual([
      "long-poll",
      "spawn-delay",
      "wake-delay",
      "sched",
    ]);
  });

  it("keeps predicate detectors out of the ranking, in detector order", () => {
    const { ranked: rankedFlags, counted: countedFlags } = redFlagsOverview([
      counted("cpu-sampled", 1249),
      ranked("long-poll", 900_000),
      counted("uninstrumented", 8473),
    ]);
    expect(rankedFlags.map((s) => s.type)).toEqual(["long-poll"]);
    expect(countedFlags.map((n) => n.type)).toEqual(["cpu-sampled", "uninstrumented"]);
  });

  it("puts every flag in exactly one list, even one with no worst value", () => {
    const summary = [ranked("long-poll", null), counted("cpu-sampled", 3)];
    const { ranked: rankedFlags, counted: countedFlags } = redFlagsOverview(summary);
    expect(rankedFlags).toEqual([]);
    expect(countedFlags.map((n) => n.type)).toEqual(["long-poll", "cpu-sampled"]);
  });

  it("does not reorder its input", () => {
    const summary = [ranked("sched", 1), ranked("long-poll", 2)];
    redFlagsOverview(summary);
    expect(summary.map((s) => s.type)).toEqual(["sched", "long-poll"]);
  });
});

describe("severityTier", () => {
  it("is high from 10ms, elevated from 1ms, low below", () => {
    expect(severityTier(10_000_000)).toBe("high");
    expect(severityTier(9_999_999)).toBe("elevated");
    expect(severityTier(1_000_000)).toBe("elevated");
    expect(severityTier(999_999)).toBe("low");
    expect(severityTier(0)).toBe("low");
  });
});

describe("stallAxisPosition", () => {
  it("places durations on a 1us..1s log axis, clamped at both ends", () => {
    expect(stallAxisPosition(0)).toBe(0);
    expect(stallAxisPosition(Number.NaN)).toBe(0);
    expect(stallAxisPosition(1_000)).toBe(0);
    expect(stallAxisPosition(1_000_000)).toBeCloseTo(0.5);
    expect(stallAxisPosition(1_000_000_000)).toBe(1);
    expect(stallAxisPosition(60_000_000_000)).toBe(1);
  });

  it("puts the tick labels in increasing order inside the axis", () => {
    const positions = STALL_AXIS_TICKS.map((t) => stallAxisPosition(t.ns));
    expect(positions).toEqual([...positions].sort((a, b) => a - b));
    for (const p of positions) {
      expect(p).toBeGreaterThan(0);
      expect(p).toBeLessThan(1);
    }
  });
});
