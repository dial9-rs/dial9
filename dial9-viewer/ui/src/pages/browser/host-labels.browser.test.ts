// Keyboard and pointer behaviour of the virtualized host labels in Chromium,
// against a mocked 2000-host /api/browse. Only rows near the viewport are
// built, so these pin what a real browser does at the edge of the built rows.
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

const HOSTS = 2000;
const FROM = 1_775_761_800; // 2026-04-09T19:10:00Z
const TO = FROM + 3600;

/** One object per row; sizes fall with the row index, which fixes the row order. */
function listing(unknown: (row: number) => boolean) {
  const objects = Array.from({ length: HOSTS }, (_, row) => {
    const name = String(row).padStart(4, "0");
    const key = unknown(row)
      ? `traces/2026-04-09/1900/demo/local/odd-${name}/abcd/${FROM + 60}-0.bin.gz`
      : `traces/version=1/date=2026-04-09/service=api/time=1910/instance=host-${name}/boot=boot-a/${FROM + 60}-0.bin.gz`;
    return { key, size: 1_000_000 - row, last_modified: new Date((FROM + 120) * 1000).toISOString() };
  });
  return { objects, truncated: false };
}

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
beforeEach(async () => {
  context = await browser.newContext({ viewport: { width: 1400, height: 900 } });
  page = await context.newPage();
  errors = [];
  page.on("pageerror", error => errors.push(error.message));
  await page.route("**/api/config", route => route.fulfill({
    json: { default_bucket: "synthetic", source_layout: "time-partitioned" },
  }));
});
afterEach(async () => {
  await context?.close();
  expect(errors).toEqual([]);
});

async function open(unknown: (row: number) => boolean = () => false) {
  const body = listing(unknown);
  await page.route("**/api/browse?**", route => route.fulfill({ json: body }));
  await page.goto(`${origin}/index.html?bucket=synthetic&prefix=traces&service=api&from=${FROM}&to=${TO}`);
  await page.locator('#heatmap-labels [data-row="0"]').waitFor();
}

interface LabelState {
  /** The focused label's row, or the focused element's id outside the column. */
  active: string | null;
  /** The focused row is at least partly inside the scroll viewport. */
  visible: boolean;
  /** The window's rows, in the column's flow. */
  first: number;
  last: number;
  scrollTop: number;
}

const state = () => page.evaluate((): LabelState => {
  const body = document.querySelector("#heatmap-body")!;
  const labels = document.querySelector("#heatmap-labels")!;
  const active = document.activeElement as HTMLElement | null;
  const rows = [...labels.querySelectorAll<HTMLElement>("[data-row]")]
    .filter(el => el.style.position !== "absolute")
    .map(el => Number(el.getAttribute("data-row")));
  const r = active?.getBoundingClientRect();
  const b = body.getBoundingClientRect();
  return {
    active: active && labels.contains(active) ? active.getAttribute("data-row") : active?.id ?? null,
    visible: !!r && r.bottom > b.top && r.top < b.top + body.clientHeight,
    first: Math.min(...rows),
    last: Math.max(...rows),
    scrollTop: body.scrollTop,
  };
});

/** Presses Tab `count` times and returns the focused row after each press. */
async function tabs(count: number, key = "Tab") {
  const seen: (string | null)[] = [];
  for (let i = 0; i < count; i++) {
    await page.keyboard.press(key);
    const s = await state();
    if (/^\d+$/.test(s.active ?? "")) expect(s.visible, `row ${s.active} after ${key} ${i + 1}`).toBe(true);
    seen.push(s.active);
  }
  return seen;
}

/** A label row's height, as the page lays it out. */
const rowHeight = () => page.evaluate(() =>
  document.querySelector<HTMLElement>("#heatmap-labels [data-row]")!.getBoundingClientRect().height);

/** Scrolls the body to `row` and waits until the label window holds it. */
async function scrollToRow(row: number) {
  await page.evaluate(top => { document.querySelector("#heatmap-body")!.scrollTop = top; }, row * await rowHeight());
  await expect.poll(async () => {
    const { first, last } = await state();
    return first <= row && row <= last;
  }, { message: `the label window holds row ${row}` }).toBe(true);
}

const rowNames = (from: number, to: number, step = 1) =>
  Array.from({ length: Math.abs(to - from) + 1 }, (_, i) => String(from + i * step));

describe("virtualized host labels", () => {
  it("Tab and Shift+Tab step through every host past the built rows", async () => {
    await open();
    const { last } = await state();
    expect(last).toBeLessThan(200);

    await page.focus('#heatmap-labels [data-row="0"]');
    expect(await tabs(last + 20)).toEqual(rowNames(1, last + 20));
    const after = await state();
    expect(after.first).toBeGreaterThan(0);
    expect(await tabs(last + 20, "Shift+Tab")).toEqual(rowNames(last + 19, 0, -1));
  });

  it("Tab skips unknown-layout rows, which hold no control", async () => {
    await open(row => row >= 10 && row < 400);
    await page.focus('#heatmap-labels [data-row="9"]');

    expect(await tabs(2)).toEqual(["400", "401"]);
    expect((await state()).first).toBeGreaterThan(9);
    expect(await tabs(3, "Shift+Tab")).toEqual(["400", "9", "8"]);
  });

  it("Tab into the column lands on the first host and Shift+Tab on the last, wherever it is scrolled", async () => {
    await open();
    await scrollToRow(1500);

    await page.focus("#heatmap-host-filter");
    expect(await tabs(1)).toEqual(["0"]);
    expect((await state()).scrollTop).toBe(0);
    expect(await tabs(1, "Shift+Tab")).toEqual(["heatmap-host-filter"]);

    await scrollToRow(500);
    await page.focus("#heatmap-plot");
    expect(await tabs(3, "Shift+Tab")).toEqual(["1999", "1998", "1997"]);
    expect(await tabs(3)).toEqual(["1998", "1999", "heatmap-plot"]);
  });

  it("Tab reaches the hosts when the built rows are all unknown-layout", async () => {
    await open(row => row < 400);
    await page.focus("#heatmap-host-filter");
    expect(await tabs(2)).toEqual(["400", "401"]);
    await page.focus("#heatmap-plot");
    expect(await tabs(1, "Shift+Tab")).toEqual(["1999"]);
  });

  it("Shift+Tab from the first host leaves the column after it is scrolled away", async () => {
    await open();
    await page.focus('#heatmap-labels [data-row="0"]');
    await scrollToRow(1500);
    expect((await state()).active).toBe("0");

    await page.keyboard.press("Shift+Tab");
    expect((await state()).active).toBe("heatmap-host-filter");
  });

  it("a click on the last built row focuses that host", async () => {
    await open();
    const { last } = await state();

    await page.locator(`#heatmap-labels [data-row="${last}"]`).click();

    await expect.poll(() => page.locator("#heatmap-labels [data-row]").allTextContents())
      .toEqual([`api / host-${String(last).padStart(4, "0")}`]);
  });

  it("rows rebuilt by Tab keep the selection highlight", async () => {
    await open();
    // Select the bottom few on-screen rows, which stay built after the Tab below.
    const shown = await page.evaluate(h => Math.floor(document.querySelector("#heatmap-body")!.clientHeight / h), await rowHeight());
    const [r0, r1] = [shown - 6, shown - 1];
    const row = (r: number) => page.locator(`#heatmap-labels [data-row="${r}"]`).boundingBox();
    const plot = (await page.locator("#heatmap-plot").boundingBox())!;
    const [top, bottom] = [(await row(r0))!, (await row(r1))!];
    await page.mouse.move(plot.x + 20, top.y + top.height / 2);
    await page.mouse.down();
    await page.mouse.move(plot.x + plot.width / 2, bottom.y + bottom.height / 2, { steps: 5 });
    await page.mouse.up();
    const selected = () => page.locator("#heatmap-labels .sel").evaluateAll(
      els => els.map(el => el.getAttribute("data-row")));
    expect(await selected()).toEqual(rowNames(r0, r1));

    const { last } = await state();
    await page.focus(`#heatmap-labels [data-row="${last}"]`);
    await tabs(1);
    const after = await state();
    expect(after.last).toBeGreaterThan(last);
    expect(after.first).toBeLessThanOrEqual(r0);
    expect(await selected()).toEqual(rowNames(r0, r1));
  });

  it("scrolling past a focused row never moves the view back", async () => {
    await open();
    await page.focus('#heatmap-labels [data-row="5"]');

    const moved = await page.evaluate(async h => {
      const body = document.querySelector("#heatmap-body")!;
      const frame = () => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
      for (let top = 0; top <= 300 * h; top += h) {
        body.scrollTop = top;
        await frame();
        if (body.scrollTop !== top) return { setTo: top, got: body.scrollTop };
      }
      return null;
    }, await rowHeight());
    expect(moved).toBeNull();
    expect((await state()).active).toBe("5");
    expect(await page.locator('#heatmap-labels [data-row="6"]').count()).toBe(0);

    // Tab and Shift+Tab from the kept row move to its own neighbours.
    expect(await tabs(1)).toEqual(["6"]);
    expect(await tabs(2, "Shift+Tab")).toEqual(["5", "4"]);
  });

  it.each(["keyboard", "click"] as const)(
    "Show all hosts (%s) scrolls the focused host back into view",
    async how => {
      await open();
      await scrollToRow(1500);
      await page.locator("#heatmap-labels .row", { hasText: "host-1520" }).click();
      await expect.poll(() => page.locator("#heatmap-labels .row").count()).toBe(1);

      if (how === "keyboard") {
        await page.focus("#heatmap-show-all-hosts");
        await page.keyboard.press("Enter");
      } else {
        await page.locator("#heatmap-show-all-hosts").click();
      }
      await expect.poll(() => page.locator("#heatmap-labels .row").count()).toBeGreaterThan(1);

      const after = await state();
      expect(after.active).toBe("1520");
      expect(after.visible).toBe(true);
    },
  );
});
