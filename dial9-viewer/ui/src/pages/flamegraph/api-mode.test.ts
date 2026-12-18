// The aggregated flamegraph's time-range readout and facet options

import { describe, it, expect } from "vitest";
import { accumulateFacets, utcRange, type AvailFacet } from "./api-mode.js";

const ns = (iso: string): number => Date.parse(iso) * 1e6;

describe("utcRange", () => {
  it("dates the start, times the end, and names the zone", () => {
    expect(
      utcRange(ns("2026-09-16T11:26:00Z"), ns("2026-09-16T11:34:04Z")),
    ).toBe("2026/09/16 11:26:00 → 11:34:04 UTC");
  });

  it("renders UTC wall-clock regardless of the host timezone", () => {
    const label = utcRange(ns("2026-01-01T00:30:00Z"), ns("2026-01-01T01:00:00Z"));
    expect(label).toBe("2026/01/01 00:30:00 → 01:00:00 UTC");
  });

  it("dates the end too when the range crosses midnight", () => {
    expect(
      utcRange(ns("2026-09-16T23:50:00Z"), ns("2026-09-17T00:10:00Z")),
    ).toBe("2026/09/16 23:50:00 \u2192 2026/09/17 00:10:00 UTC");
  });

  it("keeps 24h times past noon", () => {
    expect(
      utcRange(ns("2026-09-16T13:05:00Z"), ns("2026-09-16T23:59:59Z")),
    ).toBe("2026/09/16 13:05:00 → 23:59:59 UTC");
  });
});

describe("accumulateFacets", () => {
  const meta = (hosts: string[], matched?: string[]) => ({
    facets: [{ name: "host", label: "Host", values: hosts }],
    scope: {
      service: null,
      hosts: [],
      start_ns: null,
      end_ns: null,
      filters: {},
      ...(matched ? { matched_hosts: matched } : {}),
    },
  });
  const hostOptions = (facets: Record<string, AvailFacet>) =>
    [...(facets["host"]?.values ?? [])].sort();

  it("lists every matched host, even when they arrive before the host facet", () => {
    const facets: Record<string, AvailFacet> = {};
    const seed = new Set<string>();
    accumulateFacets(facets, { ...meta([], ["a", "b", "c"]), facets: [] }, seed);
    // Only the first tree event carries matched_hosts.
    accumulateFacets(facets, meta(["b"]), seed);
    expect(hostOptions(facets)).toEqual(["a", "b", "c"]);
  });

  it("still seeds the link's own host list", () => {
    const facets: Record<string, AvailFacet> = {};
    accumulateFacets(facets, meta(["a"]), new Set(["a", "d"]));
    expect(hostOptions(facets)).toEqual(["a", "d"]);
  });
});
