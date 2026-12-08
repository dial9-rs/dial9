// Mounted-browser regressions for the viewer toolbar (#1020): the top bar
// stays on one row on common desktop widths (the issue's 1671px included)
// instead of flowing onto several rows, without squeezing the file name,
// service/host chips or stats below their minimum widths (their full text is
// in tooltips), and the red-flags control
// that made it wrap opens a panel ranked worst first whose occurrences jump
// the timeline to that exact stall.
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { chromium, type Browser, type BrowserContext, type Page } from "playwright";
import { fileURLToPath } from "node:url";
import { spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";

let vite: ChildProcess;
let browser: Browser;
let context: BrowserContext;
let page: Page;
let origin: string;
let errors: string[];

beforeAll(async () => {
  const env = { ...process.env };
  delete env.VITEST;
  vite = spawn(process.execPath, ["--input-type=module", "-e", `
    import { createServer } from "vite";
    const server = await createServer({ server: { host: "127.0.0.1", port: 0 }, logLevel: "error" });
    await server.listen();
    process.send(server.httpServer.address().port);
    const close = async () => { await server.close(); process.exit(); };
    process.on("message", close);
    process.on("disconnect", close);
  `], { cwd: fileURLToPath(new URL("../../../", import.meta.url)), env,
    stdio: ["ignore", "pipe", "pipe", "ipc"] });
  let output = "";
  vite.stdout?.on("data", chunk => { output += String(chunk); });
  vite.stderr?.on("data", chunk => { output += String(chunk); });
  const port = await new Promise<number>((resolve, reject) => {
    vite.once("message", value => resolve(Number(value)));
    vite.once("error", reject);
    vite.once("exit", () => reject(new Error(`Browser fixture server exited before readiness:\n${output}`)));
  });
  origin = `http://127.0.0.1:${port}`;
  browser = await chromium.launch(process.env.DIAL9_TEST_CHROMIUM_EXECUTABLE
    ? { executablePath: process.env.DIAL9_TEST_CHROMIUM_EXECUTABLE } : {});
});
afterAll(async () => {
  await browser?.close();
  if (vite?.connected) {
    const exited = once(vite, "exit");
    vite.send("close");
    await exited;
  }
});
beforeEach(() => { errors = []; });
afterEach(async () => {
  await context?.close();
  expect(errors).toEqual([]);
});

/** Service/host chips as an S3 handoff adds them (neutral example names). */
const HOST_CHIP = "&host=web-01.example.com";
const LONG_CHIPS = "&service=checkout-api&host=batch-worker-0042.us-west-2.example.com";

async function openDemo(width: number, query = "", init?: () => void) {
  context = await browser.newContext({ viewport: { width, height: 900 } });
  page = await context.newPage();
  page.on("pageerror", error => errors.push(error.message));
  if (init !== undefined) await page.addInitScript(init);
  await page.goto(`${origin}/?trace=/demo-trace.bin${query}`);
  await page.locator("#d9-btn-field-charts").waitFor();
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
}

interface Layout {
  /** Distinct row tops (px) of the toolbar's visible controls. */
  rows: number[];
  /** Controls whose right edge runs past the viewport. */
  offscreen: string[];
  /** The toolbar's height over its tallest control's: catches a control
   *  that grows taller by wrapping its own text, which `rows` cannot see. */
  heightRatio: number;
  /** The file name is cut short (the stats and chips give way first). */
  nameTruncated: boolean;
  /** The narrowest box of the file name, identity chips and stats (px). */
  narrowestFilePart: number;
  /** File-info texts cut short by an ellipsis. */
  fileTruncated: string[];
}

function measure(): Promise<Layout> {
  return page.evaluate(() => {
    const toolbar = document.querySelector<HTMLElement>(".d9-toolbar")!;
    const controls = [...toolbar.querySelectorAll<HTMLElement>(
      ":scope > :not(.d9-toolbar-slot, .d9-toolbar-controls), .d9-toolbar-end > :not(.d9-toolbar-slot), "
        + ".d9-toolbar-slot > :not(.d9-sr-only)",
    )].filter(el => el.getBoundingClientRect().width > 0);
    const name = toolbar.querySelector<HTMLElement>(".d9-file-name")!;
    const fileParts = [...toolbar.querySelectorAll<HTMLElement>(
      ".d9-file-name, .d9-file-identity-item, .d9-file-meta",
    )].map(el => el.getBoundingClientRect().width);
    const rows: number[] = [];
    for (const el of controls) {
      const r = el.getBoundingClientRect();
      const mid = (r.top + r.bottom) / 2;
      if (!rows.some(top => Math.abs(top - mid) < 12)) rows.push(mid);
    }
    const offscreen = controls
      .filter(el => el.getBoundingClientRect().right > window.innerWidth + 0.5)
      .map(el => el.className || el.tagName);
    const tallest = Math.max(...controls.map(el => el.getBoundingClientRect().height));
    return {
      rows,
      offscreen,
      heightRatio: toolbar.getBoundingClientRect().height / tallest,
      nameTruncated: name.scrollWidth > name.clientWidth,
      narrowestFilePart: Math.min(...fileParts),
      fileTruncated: [...toolbar.querySelectorAll<HTMLElement>(
        ".d9-file-name, .d9-file-identity-value, .d9-file-meta",
      )].filter(el => el.scrollWidth > el.clientWidth).map(el => el.textContent ?? ""),
    };
  });
}

/** Where the trailing group (time controls, New File, Help) sits. */
function trailing(): Promise<{ gapRight: number; midSpread: number }> {
  return page.evaluate(() => {
    const toolbar = document.querySelector<HTMLElement>(".d9-toolbar")!;
    const parts = [".d9-toolbar-end > .d9-toolbar-slot", ".d9-new-file-btn", ".d9-help-btn"]
      .map(sel => toolbar.querySelector<HTMLElement>(sel)!.getBoundingClientRect());
    const mids = parts.map(r => (r.top + r.bottom) / 2);
    const contentRight = toolbar.getBoundingClientRect().right
      - parseFloat(getComputedStyle(toolbar).paddingRight);
    return {
      gapRight: contentRight - parts[2]!.right,
      midSpread: Math.max(...mids) - Math.min(...mids),
    };
  });
}

/** A duration label ("22.8ms", "967µs", "1.2s") in nanoseconds. */
function labelNs(label: string): number {
  const m = /([\d.]+)\s*(ns|µs|us|ms|s)\b/.exec(label);
  if (m === null) throw new Error(`no duration in ${JSON.stringify(label)}`);
  const scale = { ns: 1, "µs": 1e3, us: 1e3, ms: 1e6, s: 1e9 }[m[2]!]!;
  return Number(m[1]) * scale;
}

/** The view window and selected poll start, from the synced URL. */
async function urlView(): Promise<{ start: number; end: number; poll: number | null }> {
  const url = new URL(page.url());
  const poll = url.searchParams.get("poll");
  return {
    start: Number(url.searchParams.get("start")),
    end: Number(url.searchParams.get("end")),
    poll: poll === null ? null : Number(poll.split(":")[0]),
  };
}

/** The status bar's view range and selection, read after the store's next
 *  paint (the URL lags the store by its sync debounce). */
async function afterPaint(): Promise<void> {
  await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
}
async function statusView(): Promise<string> {
  await afterPaint();
  return page.locator("[data-status-view]").innerText();
}
async function statusSelection(): Promise<string> {
  await afterPaint();
  return (await page.locator("[data-status-selection]").innerText()).replace(/\s+/g, " ").trim();
}

/** One detector's group in the open panel, expanded. Tests that need poll
 *  and task selection use long-poll, whichever detector the demo ranks worst. */
async function detectorGroup(type: string) {
  const group = page.locator(`.d9-redflags-group[data-detector="${type}"]`);
  if (!(await group.evaluate(d => (d as HTMLDetailsElement).open))) {
    await group.locator(":scope > summary").click();
  }
  return group;
}

const summary = () => page.locator(".d9-redflags-summary");
const summaryText = () => summary().evaluate(el => el.textContent!.replace(/\s+/g, " ").trim());
const menuOpen = () => page.$eval(".d9-redflags-menu", d => (d as HTMLDetailsElement).open);

describe("viewer toolbar layout (#1020)", () => {
  // The demo trace embeds a service, so it always shows one chip.
  it.each([
    [1671, ""],
    [1920, ""],
    [1920, LONG_CHIPS],
    [2560, LONG_CHIPS],
  ])("keeps the toolbar on one row at %ipx (extra chips: %s)", async (width, query) => {
    await openDemo(width, query);
    const layout = await measure();
    expect(layout.rows).toHaveLength(1);
    expect(layout.heightRatio).toBeLessThan(1.6);
    expect(layout.offscreen).toEqual([]);
    expect(layout.nameTruncated).toBe(false);
    expect(layout.narrowestFilePart).toBeGreaterThanOrEqual(77);
  });

  it.each([1720, 1671, 1440, 1280, 640])(
    "keeps every file-info part at its minimum width or more at %ipx with long chips",
    async (width) => {
      await openDemo(width, LONG_CHIPS);
      const layout = await measure();
      expect(layout.narrowestFilePart).toBeGreaterThanOrEqual(77);
      expect(layout.nameTruncated).toBe(false);
      expect(layout.offscreen).toEqual([]);
    },
  );

  it.each([1720, 1440, 1024])(
    "keeps the time controls, New File and Help together at the right edge at %ipx",
    async (width) => {
      await openDemo(width, HOST_CHIP);
      const end = await trailing();
      expect(Math.abs(end.gapRight)).toBeLessThan(1);
      expect(end.midSpread).toBeLessThan(12);
    },
  );

  // Shrinking the file info is only worth it when it buys the single row.
  it.each([
    [1600, LONG_CHIPS],
    [1440, LONG_CHIPS],
    [1280, HOST_CHIP],
    [1280, ""],
  ])("shows the file info in full when the controls wrap anyway at %ipx (extra chips: %s)",
    async (width, query) => {
      await openDemo(width, query);
      const layout = await measure();
      expect(layout.rows).toHaveLength(2);
      expect(layout.fileTruncated).toEqual([]);
      expect(Math.abs((await trailing()).gapRight)).toBeLessThan(1);
    });

  it.each([360, 320])("runs nothing off-screen at %ipx with long chips", async (width) => {
    await openDemo(width, LONG_CHIPS);
    expect((await measure()).offscreen).toEqual([]);
  });

  it("takes at most two rows at 1600px with long chips", async () => {
    await openDemo(1600, LONG_CHIPS);
    const layout = await measure();
    expect(layout.rows.length).toBeLessThanOrEqual(2);
    expect(layout.offscreen).toEqual([]);
  });

  it.each([1280, 1024, 900, 640])("wraps rather than running off-screen at %ipx", async (width) => {
    await openDemo(width);
    const layout = await measure();
    if (width >= 900) expect(layout.rows.length).toBeLessThanOrEqual(3);
    expect(layout.offscreen).toEqual([]);
  });
});

describe("red-flags panel (#1020)", () => {
  it("summarizes the worst stall and opens a panel ranked worst first", async () => {
    await openDemo(1600);
    const chip = await summaryText();
    // Named "Problem areas", with the worst stall under the name.
    expect(chip).toMatch(/^Problem areas worst \S/);
    expect(await summary().getAttribute("aria-label")).toMatch(/^Problem areas: worst \S/);
    expect(await page.locator(".d9-redflags-name").isVisible()).toBe(true);
    // The aria-label is the name; the visible copy is hidden so it is not
    // read again as the summary's description.
    expect(await summary().evaluate(el =>
      [...el.children].every(c => c.getAttribute("aria-hidden") === "true"))).toBe(true);
    expect(await menuOpen()).toBe(false);
    const background = () => summary().evaluate(el => getComputedStyle(el).backgroundColor);
    const idle = await background();
    await summary().hover();
    expect(await background()).not.toBe(idle);

    await summary().click();
    expect(await menuOpen()).toBe(true);
    const panel = await page.evaluate(() => {
      const el = document.querySelector<HTMLElement>(".d9-redflags-panel")!;
      const r = el.getBoundingClientRect();
      const groups = [...el.querySelectorAll<HTMLDetailsElement>(".d9-redflags-group")];
      return {
        left: r.left,
        right: r.right,
        stalls: groups.filter(g => g.querySelector(".d9-redflags-row") !== null).map(g => ({
          open: g.open,
          value: g.querySelector(".d9-redflags-value")!.textContent!,
          occurrences: [...g.querySelectorAll(".d9-redflags-occ-value")].map(o => o.textContent!),
        })),
        notes: groups.filter(g => g.querySelector(".d9-redflags-note") !== null).map(g => g.open),
      };
    });
    expect(panel.left).toBeGreaterThanOrEqual(0);
    expect(panel.right).toBeLessThanOrEqual(1600);
    expect(panel.stalls.length).toBeGreaterThan(1);
    // Detectors worst first; the chip names the worst one.
    const worst = panel.stalls.map(s => labelNs(s.value));
    expect(worst).toEqual([...worst].sort((a, b) => b - a));
    expect(chip).toContain(panel.stalls[0]!.value);
    // Announced to screen readers, as the old inline chip was.
    const status = await page.locator('.d9-toolbar [role="status"]').textContent();
    expect(status).toMatch(/^Problem areas: worst /);
    expect(status).toContain(panel.stalls[0]!.value);
    // Only the worst detector starts open; notes stay folded under the stalls.
    expect(panel.stalls.map(s => s.open)).toEqual(panel.stalls.map((_, i) => i === 0));
    expect(panel.notes.every(open => !open)).toBe(true);
    for (const stall of panel.stalls) {
      expect(stall.occurrences.length).toBeGreaterThan(0);
      expect(stall.occurrences.length).toBeLessThanOrEqual(5);
      // Each detector's first occurrence is its worst.
      expect(stall.occurrences[0]).toBe(stall.value);
    }
  });

  it("clicking an occurrence frames and selects that exact stall", async () => {
    await openDemo(1600);
    // Zoom in on the middle of the trace, away from the listed stalls, and
    // scroll a long issues list away from its top.
    for (let i = 0; i < 6; i++) await page.locator("#btn-zoom-in").click();
    await page.waitForFunction(() => new URL(location.href).searchParams.has("start"));
    await page.locator("[data-poi-filter]").selectOption("long-poll");
    await expect.poll(() => page.$eval(".d9-rail-list", list => {
      list.scrollTop = list.scrollHeight;
      return list.scrollTop;
    })).toBeGreaterThan(200);
    const before = await urlView();

    await summary().click();
    const occurrence = (await detectorGroup("long-poll")).locator(".d9-redflags-occurrence").nth(2);
    const label = {
      worker: await occurrence.locator(".d9-redflags-occ-worker").innerText(),
      time: await occurrence.locator(".d9-redflags-occ-time").innerText(),
      value: await occurrence.locator(".d9-redflags-occ-value").innerText(),
    };
    await occurrence.click();
    await page.waitForFunction(() => new URL(location.href).searchParams.has("poll"));

    expect(await menuOpen()).toBe(false);
    const after = await urlView();
    // The view moved: it now frames the selected poll, which was off-screen.
    expect(after.poll).not.toBeNull();
    expect(before.start <= after.poll! && after.poll! <= before.end).toBe(false);
    expect(after.start).toBeLessThanOrEqual(after.poll!);
    expect(after.end).toBeGreaterThan(after.poll!);
    expect(after.end - after.start).toBeLessThan(before.end - before.start);
    // The issues rail selects the same occurrence (as a rail click would).
    const row = page.locator(".d9-rail-row.on");
    await expect.poll(() => row.count()).toBe(1);
    const title = await row.getAttribute("title");
    for (const part of [label.worker, label.time, label.value]) expect(title).toContain(part);
    expect(await page.locator("[data-status-selection]").innerText()).toMatch(/selected/i);
    // ...and that row is scrolled into the rail's view, clear of its
    // (sticky) header cells.
    await expect.poll(() => page.evaluate(() => {
      const list = document.querySelector(".d9-rail-list")!.getBoundingClientRect();
      const head = document.querySelector(".d9-rail-list thead th")!.getBoundingClientRect();
      const r = document.querySelector(".d9-rail-row.on")!.getBoundingClientRect();
      return r.top >= head.bottom - 0.5 && r.bottom <= list.bottom + 0.5;
    })).toBe(true);
    // Focus goes back to the control, not to <body>.
    expect(await page.evaluate(() => document.activeElement?.className)).toBe("d9-redflags-summary");
  });

  it("fits its two-line name within the toolbar row's height", async () => {
    await openDemo(1671);
    // The app title is two lines too; a taller slot would deepen the row.
    const { slot, title } = await page.evaluate(() => ({
      slot: document.querySelector(".d9-redflags-menu")!.closest(".d9-toolbar-slot")!
        .getBoundingClientRect().height,
      title: document.querySelector(".d9-app-title")!.getBoundingClientRect().height,
    }));
    expect(slot).toBeLessThanOrEqual(title + 0.5);
  });

  it("keeps its name off the chip's border and opens the panel 4px below the chip", async () => {
    await openDemo(1671);
    const gap = await page.evaluate(() => {
      const chip = document.querySelector(".d9-redflags-summary")!;
      const name = document.querySelector(".d9-redflags-name")!;
      return name.getBoundingClientRect().top - chip.getBoundingClientRect().top
        - parseFloat(getComputedStyle(chip).borderTopWidth);
    });
    expect(gap).toBeGreaterThanOrEqual(2);
    await summary().click();
    // Placed on the toggle event, so wait for it.
    await expect.poll(() => page.evaluate(() =>
      document.querySelector(".d9-redflags-panel")!.getBoundingClientRect().top
        - document.querySelector(".d9-redflags-summary")!.getBoundingClientRect().bottom))
      .toBeCloseTo(4, 0);
  });

  it("keeps its muted text at 4.5:1 or more on every tier, idle and hovered", async () => {
    await openDemo(1600);
    // WCAG contrast of the muted name against the chip, its translucent
    // background composited over the toolbar's.
    const contrast = () => page.evaluate(() => {
      const rgba = (c: string) => (c.match(/[\d.]+/g) ?? []).map(Number);
      const luminance = (rgb: number[]) => {
        const f = (v: number) => {
          const s = v / 255;
          return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
        };
        return 0.2126 * f(rgb[0]!) + 0.7152 * f(rgb[1]!) + 0.0722 * f(rgb[2]!);
      };
      const chip = document.querySelector(".d9-redflags-summary")!;
      const under = rgba(getComputedStyle(document.querySelector(".d9-toolbar")!).backgroundColor);
      const [r, g, b, a = 1] = rgba(getComputedStyle(chip).backgroundColor);
      const bg = [r!, g!, b!].map((v, i) => v * a + under[i]! * (1 - a));
      const fg = rgba(getComputedStyle(document.querySelector(".d9-redflags-name")!).color);
      const [hi, lo] = [luminance(fg), luminance(bg)].sort((x, y) => y - x);
      return (hi! + 0.05) / (lo! + 0.05);
    });
    // The demo's worst stall is red; set each tier the way the toolbar does.
    for (const tier of ["high", "elevated", "low"]) {
      await summary().evaluate((el, t) => el.setAttribute("data-tier", t), tier);
      await page.mouse.move(5, 500);
      expect(await contrast(), `${tier} idle`).toBeGreaterThanOrEqual(4.5);
      await summary().hover();
      expect(await contrast(), `${tier} hovered`).toBeGreaterThanOrEqual(4.5);
    }
  });

  it("lists a whole detector in the rail without moving the view", async () => {
    await openDemo(1600);
    await page.locator("#btn-zoom-in").click();
    await page.waitForFunction(() => new URL(location.href).searchParams.has("start"));
    const before = await statusView();

    await summary().click();
    const worst = page.locator(".d9-redflags-group[open]");
    const type = await worst.getAttribute("data-detector");
    const more = worst.locator(".d9-redflags-all");
    expect(await more.innerText()).toBe("More in the issues rail");
    await more.click();

    expect(await menuOpen()).toBe(false);
    await expect.poll(() => page.locator("[data-poi-filter]").inputValue()).toBe(type);
    expect(await page.locator(".d9-rail-row.on").count()).toBe(0);
    expect(await statusView()).toBe(before);
  });

  it("closes on a press outside it, including another toolbar menu", async () => {
    await openDemo(1600);
    await summary().click();
    expect(await menuOpen()).toBe(true);
    await page.locator("[data-info-menu] > summary").click();
    expect(await menuOpen()).toBe(false);
    expect(await page.$eval("[data-info-menu]", d => (d as HTMLDetailsElement).open)).toBe(true);
    await page.mouse.click(800, 600);
    expect(await page.$eval("[data-info-menu]", d => (d as HTMLDetailsElement).open)).toBe(false);
  });

  it("starts a new trace with only its worst detector open", async () => {
    await openDemo(1600);
    for (let i = 0; i < 2; i++) await page.locator("#btn-zoom-in").click();
    await summary().click();
    const groups = page.locator(".d9-redflags-group > summary");
    await groups.nth(0).click();
    await groups.nth(2).click();
    const openStates = () => page.$$eval(".d9-redflags-group", gs =>
      gs.map(g => (g as HTMLDetailsElement).open));
    expect((await openStates()).slice(0, 3)).toEqual([false, false, true]);
    await page.keyboard.press("Escape");

    await page.locator("#d9-btn-set-range").click();
    await page.locator("#d9-btn-clear-range:not(.d9-hidden)").waitFor();
    await expect.poll(async () => (await openStates()).map((open, i) => open === (i === 0)))
      .not.toContain(false);
  });

  it("shows every other axis label in a narrow panel, without collisions", async () => {
    await openDemo(360);
    await summary().click();
    const labels = await page.$$eval(".d9-redflags-axis > span", spans => spans
      .map(s => s.getBoundingClientRect())
      .filter(r => r.width > 0)
      .map(r => ({ left: r.left, right: r.right })));
    expect(labels.length).toBeGreaterThanOrEqual(2);
    for (let i = 1; i < labels.length; i++) {
      expect(labels[i]!.left).toBeGreaterThan(labels[i - 1]!.right);
    }
  });

  it("does not scroll the rail when a fully visible row is clicked", async () => {
    await openDemo(1600);
    await page.locator("[data-poi-filter]").selectOption("long-poll");
    await expect.poll(() => page.$eval(".d9-rail-list", list => {
      list.scrollTop = 220;
      return list.scrollTop;
    })).toBe(220);
    // The first row wholly below the sticky header.
    const index = await page.evaluate(() => {
      const head = document.querySelector(".d9-rail-list thead th")!.getBoundingClientRect().bottom;
      return [...document.querySelectorAll(".d9-rail-list .d9-rail-row")]
        .findIndex(r => r.getBoundingClientRect().top >= head);
    });
    await page.locator(".d9-rail-list .d9-rail-row").nth(index).click();
    await expect.poll(() => page.locator(".d9-rail-row.on").count()).toBe(1);
    await afterPaint();
    expect(await page.$eval(".d9-rail-list", list => list.scrollTop)).toBe(220);
  });

  it("closes when focus moves out of it", async () => {
    await openDemo(1600);
    await summary().focus();
    await page.keyboard.press("Enter");
    expect(await menuOpen()).toBe(true);
    const focusInMenu = () => page.evaluate(() =>
      document.querySelector(".d9-redflags-menu")!.contains(document.activeElement));
    for (let i = 0; i < 80 && await focusInMenu(); i++) await page.keyboard.press("Tab");
    expect(await focusInMenu()).toBe(false);
    expect(await menuOpen()).toBe(false);
  });

  it("keeps the info menu open while one of its copy buttons runs without a clipboard API", async () => {
    // Without navigator.clipboard (plain http), the copy focuses a textarea
    // on <body>; that is not focus leaving the menu.
    await openDemo(1600, "", () => {
      Object.defineProperty(navigator, "clipboard", { value: undefined, configurable: true });
    });
    await page.locator("[data-info-menu] > summary").click();
    const copy = page.locator("[data-info-menu] .d9-kv-copy").first();
    await copy.waitFor();
    await copy.click();
    await afterPaint();
    expect(await page.$eval("[data-info-menu]", d => (d as HTMLDetailsElement).open)).toBe(true);
  });

  it("Escape closes the panel before it clears the selection", async () => {
    await openDemo(1600);
    await summary().click();
    await (await detectorGroup("long-poll")).locator(".d9-redflags-occurrence").first().click();
    await page.waitForFunction(() => new URL(location.href).searchParams.has("task"));

    await summary().click();
    expect(await menuOpen()).toBe(true);
    await (await detectorGroup("long-poll")).locator(".d9-redflags-occurrence").first().focus();
    const selected = await statusSelection();
    expect(selected).not.toMatch(/no selection/i);
    await page.keyboard.press("Escape");
    expect(await menuOpen()).toBe(false);
    expect(await statusSelection()).toBe(selected);
    expect(await page.evaluate(() => document.activeElement?.className)).toBe("d9-redflags-summary");

    // With the panel closed (its worst group still open inside it), Escape
    // falls through as before the panel opened: the inspector drops the poll,
    // then the task selection clears.
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !new URL(location.href).searchParams.has("poll"));
    expect(new URL(page.url()).searchParams.has("task")).toBe(true);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => !new URL(location.href).searchParams.has("task"));
  });
});
