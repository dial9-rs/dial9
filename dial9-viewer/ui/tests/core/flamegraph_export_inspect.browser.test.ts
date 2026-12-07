// #956: the Inspect (butterfly) SVG export's embedded script, run in Chromium.
// Zoom stays within the clicked section, the focus band resets it, and search
// matches the focus band by name only.
import { afterAll, beforeAll, beforeEach, expect, it } from "vitest";
import { chromium, type Browser, type Page } from "playwright";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { inspectToInteractiveSvg } = require("../../flamegraph_export.js");

interface Node {
  name: string; fullName: string; location: null; count: number; self: number;
  children: Map<string, Node>;
}
function tree(name: string, count: number, self: number, children: Node[] = []): Node {
  return { name, fullName: name, location: null, count, self,
    children: new Map(children.map((c) => [c.name, c])) };
}

// Inspecting "mid" (15 samples): callees leaf(10), other(5); callers a(10), b(5).
const svg: string = inspectToInteractiveSvg({
  focusName: "mid", focusFullName: "mid",
  callees: tree("mid", 15, 0, [tree("leaf", 10, 10), tree("other", 5, 5)]),
  callers: tree("mid", 15, 0, [tree("a", 10, 0), tree("b", 5, 0)]),
  total: 15, self: 0, rootTotal: 30, occurrences: 2,
}, { title: "demo (inspect mid)" });

let browser: Browser;
let page: Page;

beforeAll(async () => {
  try {
    browser = await chromium.launch({
      ...(process.env.DIAL9_TEST_CHROMIUM_EXECUTABLE
        ? { executablePath: process.env.DIAL9_TEST_CHROMIUM_EXECUTABLE } : {}),
    });
  } catch (error) {
    throw new Error("Flamegraph export browser tests require Chromium. Run `npx playwright install chromium`, "
      + "or set DIAL9_TEST_CHROMIUM_EXECUTABLE to an installed Chromium executable.", { cause: error });
  }
});
afterAll(async () => { await browser?.close(); });
beforeEach(async () => {
  page = await browser.newPage({ viewport: { width: 1300, height: 600 } });
  // Serve the export as a standalone SVG document, as when the file is opened
  // (its script calls history.replaceState, which about:blank rejects).
  await page.route("http://export.test/flamegraph.svg", (route) =>
    route.fulfill({ contentType: "image/svg+xml", body: svg }));
  await page.goto("http://export.test/flamegraph.svg");
  await page.waitForFunction(() => document.getElementById("details")?.firstChild != null);
});

interface FrameState { sec: string; cls: string; width: number }

// The state of every frame, looked up by the frame name in its hover text.
async function frames(p: Page): Promise<(name: string) => FrameState> {
  const all = await p.evaluate(() => {
    const out: Record<string, FrameState> = {};
    for (const g of Array.from(document.getElementById("frames")!.children)) {
      const name = g.querySelector("title")!.textContent!.split(" ")[0]!;
      out[name] = {
        sec: g.getAttribute("data-sec")!,
        cls: g.getAttribute("class") || "",
        width: parseFloat(g.querySelector("rect")!.getAttribute("width")!),
      };
    }
    return out;
  });
  return (name) => {
    const frame = all[name];
    if (!frame) throw new Error(`no frame named ${name} in the exported SVG`);
    return frame;
  };
}
const click = (p: Page, name: string) =>
  p.locator("#frames > g", { has: p.locator(`title:text-matches("^${name} ")`) }).click();
const search = (p: Page, term: string) => p.evaluate((t) => {
  (window as unknown as { search(t: string): void }).search(t);
  return document.getElementById("matched")!.textContent!.trim();
}, term);

it("zooming a callee hides the callers and keeps the focus band as context", async () => {
  await click(page, "leaf");
  const f = await frames(page);
  expect(f("a").cls).toContain("hide");
  expect(f("b").cls).toContain("hide");
  expect(f("mid").cls).toContain("parent");
  expect(f("other").cls).toContain("hide");
  expect(f("leaf").width).toBeGreaterThan(f("mid").width - 1);
});

it("zooming a caller works in the inverted direction", async () => {
  await click(page, "a");
  const f = await frames(page);
  expect(f("leaf").cls).toContain("hide");
  expect(f("b").cls).toContain("hide");
  expect(f("a").cls).not.toContain("hide");
  expect(f("a").width).toBeGreaterThan(f("mid").width - 1);
});

it("clicking the focus band resets the zoom", async () => {
  await click(page, "leaf");
  await click(page, "mid");
  const f = await frames(page);
  for (const name of ["a", "b", "leaf", "other", "mid"]) {
    expect(f(name).cls).not.toContain("hide");
    expect(f(name).cls).not.toContain("parent");
  }
});

it("search reports the matched share per section", async () => {
  expect(await search(page, "^a ")).toBe("Matched: 66.7%");
  expect(await search(page, "^mid")).toBe("Matched: 100%");
});

it("search does not match the focus band's stats text", async () => {
  // "call paths", "self" and "of all" appear only in the focus band's hover text.
  for (const term of ["call", "self", "all"]) {
    expect(await search(page, term)).toBe("");
  }
});
