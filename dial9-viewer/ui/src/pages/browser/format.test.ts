// Tests for the browser-page format helpers (format.ts). UTC-mode expectations
// are literal; local-mode expectations are round-trip properties (the test
// host's TZ is arbitrary).

import { describe, expect, it } from "vitest";
import {
  clamp,
  crossesDayBoundary,
  dateToPickerStr,
  epochSeconds,
  fmtTick,
  formatDate,
  formatEpochStr,
  formatSize,
  pickerToDate,
  timeToX,
  tzName,
  xToTime,
} from "./format.js";

describe("epochSeconds (last_modified -> epoch seconds)", () => {
  it("parses numeric epoch seconds (local-dir backend)", () => {
    expect(epochSeconds(1782760500)).toBe(1782760500);
    expect(epochSeconds("1782760500")).toBe(1782760500);
  });

  it("parses ISO-8601 strings (S3)", () => {
    expect(epochSeconds("2026-06-29T19:15:05Z")).toBe(
      Date.parse("2026-06-29T19:15:05Z") / 1000,
    );
  });

  it("returns 0 for absent / empty / unparseable / zero input", () => {
    expect(epochSeconds(undefined)).toBe(0);
    expect(epochSeconds(null)).toBe(0);
    expect(epochSeconds("")).toBe(0);
    expect(epochSeconds("not-a-date")).toBe(0);
    expect(epochSeconds(0)).toBe(0);
  });

  it("drives the mtime fallback start = keyEpoch || mtime (#627)", () => {
    const mtime = epochSeconds("2026-06-29T19:15:05Z");
    // Local traces have no key epoch (0), so the upload mtime fills in.
    const localEpoch: number = epochSeconds("not-a-date");
    expect(localEpoch || mtime).toBe(mtime);
    // S3 traces keep the key epoch even when the mtime is later.
    const s3Epoch: number = 1782760100;
    expect(s3Epoch || mtime).toBe(s3Epoch);
  });
});

describe("formatSize", () => {
  it("bytes / KB / MB bands", () => {
    expect(formatSize(0)).toBe("0 B");
    expect(formatSize(1023)).toBe("1023 B");
    expect(formatSize(1024)).toBe("1.0 KB");
    expect(formatSize(4.1 * 1024 * 1024)).toBe("4.1 MB");
    expect(formatSize(200 * 1024 * 1024)).toBe("200.0 MB");
  });
});

describe("tzName", () => {
  it("names the mode the TZ button and value labels show", () => {
    expect(tzName(false)).toBe("UTC");
    expect(tzName(true)).toBe("Local");
  });
});

describe("formatDate / formatEpochStr", () => {
  it("UTC mode renders YYYY/MM/DD HH:MM:SS", () => {
    expect(formatDate("2026-04-09T19:00:05Z", false)).toBe("2026/04/09 19:00:05");
  });
  it("returns empty and invalid inputs unchanged", () => {
    expect(formatDate("", false)).toBe("");
    expect(formatDate(undefined, false)).toBe("");
    // An unparseable date makes toISOString throw inside the try, so the
    // An invalid value is returned verbatim.
    expect(formatDate("not-a-date", false)).toBe("not-a-date");
  });
  it("epoch 0 renders empty (missing filename epoch, not an error)", () => {
    expect(formatEpochStr(0, false)).toBe("");
    expect(formatEpochStr(1744221600, false)).toBe("2025/04/09 18:00:00");
  });
  it("local mode agrees with the Date accessors", () => {
    const iso = "2026-04-09T19:00:05Z";
    const d = new Date(iso);
    const pad = (n: number) => String(n).padStart(2, "0");
    const expected =
      d.getFullYear() +
      "/" +
      pad(d.getMonth() + 1) +
      "/" +
      pad(d.getDate()) +
      " " +
      pad(d.getHours()) +
      ":" +
      pad(d.getMinutes()) +
      ":" +
      pad(d.getSeconds());
    expect(formatDate(iso, true)).toBe(expected);
  });
});

describe("fmtTick", () => {
  it("HH:MM:SS in UTC mode", () => {
    expect(fmtTick(1744221600, false)).toBe("18:00:00");
  });
  it("withDate prefixes the calendar date", () => {
    expect(fmtTick(1744221600, false, true)).toBe("2025/04/09 18:00:00");
  });
  it("withDate in local mode matches formatEpochStr", () => {
    expect(fmtTick(1744221600, true, true)).toBe(formatEpochStr(1744221600, true));
  });
});

describe("crossesDayBoundary", () => {
  // 2025-04-09 00:00:00 UTC.
  const midnight = 1744156800;
  it("false within a single UTC day", () => {
    expect(crossesDayBoundary(midnight + 3600, midnight + 7200, false)).toBe(false);
    // Full day, both ends inside it.
    expect(crossesDayBoundary(midnight, midnight + 86399, false)).toBe(false);
  });
  it("true across a UTC day boundary", () => {
    expect(crossesDayBoundary(midnight + 82800, midnight + 90000, false)).toBe(true);
  });
  it("true across a multi-month span (the dev-seed shape)", () => {
    expect(crossesDayBoundary(1744224000, 1744224000 + 400 * 86400, false)).toBe(true);
  });
  it("local mode compares local calendar dates", () => {
    // One hour on either side of a LOCAL midnight always crosses.
    const d = new Date(2026, 3, 10, 0, 0, 0); // local midnight
    const t = Math.floor(d.getTime() / 1000);
    expect(crossesDayBoundary(t - 3600, t + 3600, true)).toBe(true);
    expect(crossesDayBoundary(t + 3600, t + 7200, true)).toBe(false);
  });
});

describe("picker conversions", () => {
  it("UTC mode round-trips through the picker string", () => {
    const d = new Date("2026-04-09T18:40:00Z");
    const s = dateToPickerStr(d, false);
    expect(s).toBe("2026-04-09T18:40");
    expect(pickerToDate(s, false)!.getTime()).toBe(d.getTime());
  });
  it("local mode round-trips through the picker string", () => {
    const d = new Date(2026, 3, 9, 18, 40); // local wall-clock
    const s = dateToPickerStr(d, true);
    expect(pickerToDate(s, true)!.getTime()).toBe(d.getTime());
  });
  it("preserves seconds for precise URL-restored and zoom ranges", () => {
    const d = new Date("2026-04-09T18:40:37Z");
    const s = dateToPickerStr(d, false, true);
    expect(s).toBe("2026-04-09T18:40:37");
    expect(pickerToDate(s, false)!.getTime()).toBe(d.getTime());
  });
  it("empty picker value parses to null", () => {
    expect(pickerToDate("", false)).toBeNull();
    expect(pickerToDate("", true)).toBeNull();
  });
});

describe("geometry helpers", () => {
  it("clamp bounds", () => {
    expect(clamp(5, 0, 10)).toBe(5);
    expect(clamp(-1, 0, 10)).toBe(0);
    expect(clamp(11, 0, 10)).toBe(10);
  });
  it("timeToX and xToTime invert each other", () => {
    const t = xToTime(timeToX(150, 100, 200, 500), 100, 200, 500);
    expect(t).toBeCloseTo(150, 9);
  });
});

/** `epochSeconds` as it was before its `YYYY-MM-DDTHH:MM:SSZ` fast path. */
function epochSecondsBefore(lastModified: string | number | null | undefined): number {
  if (!lastModified) return 0;
  const n = Number(lastModified);
  if (!isNaN(n) && n > 0) return n;
  const ms = new Date(lastModified).getTime();
  return isNaN(ms) ? 0 : ms / 1000;
}

describe("epochSeconds fast path", () => {
  it("matches the general parse for every second-precision UTC timestamp shape", () => {
    const pad = (n: number, width = 2) => String(n).padStart(width, "0");
    const samples: string[] = [];
    // Every month end, leap and common years, century rules, and the clock edges.
    for (const year of [1970, 1999, 2000, 2024, 2026, 2100, 2400, 9999]) {
      for (let month = 1; month <= 12; month++) {
        for (const day of [1, 28, 29, 30, 31, 32]) {
          for (const [h, m, s] of [[0, 0, 0], [23, 59, 59], [24, 0, 0], [12, 60, 0], [12, 0, 60]]) {
            samples.push(`${pad(year, 4)}-${pad(month)}-${pad(day)}T${pad(h!)}:${pad(m!)}:${pad(s!)}Z`);
          }
        }
      }
    }
    samples.push(
      "2026-00-10T00:00:00Z", "2026-13-10T00:00:00Z", "1969-12-31T23:59:59Z", "0000-01-01T00:00:00Z",
      "2026-01-15T10:00:00z", "2026-01-15 10:00:00Z", "2026-01-15T10:00:00+", "2026-1a-15T10:00:00Z",
      "2026-01-15T10:00:00.000Z", "2026-01-15T10:00:00", "1768471200", "1768471200.5", "", "garbage",
      // A non-digit in each time field.
      "2026-04-09T-1:00:00Z", "2026-04-09T1x:00:00Z", "2026-04-09T10:-1:00Z", "2026-04-09T10:00:+5Z",
    );
    for (const value of samples) {
      expect(epochSeconds(value), value).toBe(epochSecondsBefore(value));
    }
    for (const value of [0, 1768471200, null, undefined]) {
      expect(epochSeconds(value)).toBe(epochSecondsBefore(value));
    }
  });
});
