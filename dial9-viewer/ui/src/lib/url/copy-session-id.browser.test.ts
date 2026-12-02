// Every page that tags /api requests with x-dial9-session-id offers a
// "Copy session ID" button that copies exactly that ID (issue #832). Drives the
// real pages in headless Chromium against the Vite dev server.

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
let sentIds: string[];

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
  context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  await context.grantPermissions(["clipboard-read", "clipboard-write"], { origin });
  page = await context.newPage();
  errors = [];
  sentIds = [];
  page.on("pageerror", error => errors.push(error.message));
  // No backend: record the session header each /api request carries, then
  // answer 404 so pages settle into their error states.
  // Match on the path: a `trace=/api/...` query on the page URL is not a request.
  await page.route(url => url.pathname.startsWith("/api/"), route => {
    // An untagged request records a sentinel, so it fails the ID comparison.
    sentIds.push(route.request().headers()["x-dial9-session-id"] ?? "<no session header>");
    return route.fulfill({ status: 404, body: "" });
  });
});
afterEach(async () => {
  await context?.close();
  expect(errors).toEqual([]);
});

/** Click the button inside `scope` and return what it copied plus the stored ID. */
async function copySessionId(scope = "body"): Promise<{ copied: string; stored: string | null }> {
  const button = page.locator(scope).getByRole("button", { name: "Copy session ID" });
  await button.waitFor({ state: "visible", timeout: 15_000 });
  // The name flashes to "Copied", so re-find the clicked node by its class.
  const clicked = page.locator(`${scope} button.d9-copy-session-id:visible`);
  expect(await clicked.count()).toBe(1);
  await button.click();
  await expect.poll(() => clicked.textContent()).toBe("Copied");
  return {
    copied: await page.evaluate(() => navigator.clipboard.readText()),
    stored: await page.evaluate(() => sessionStorage.getItem("dial9.session-id")),
  };
}

describe("Copy session ID", () => {
  it.each([
    // The viewer's load layer has its own button while loading; once the
    // trace is up, the status bar's is the one on screen.
    ["viewer", "/viewer.html?trace=demo-trace.bin", ".d9-status"],
    ["flamegraph", "/flamegraph.html?trace=demo-trace.bin", "body"],
    ["tokio stats", "/tokio_stats.html", "body"],
  ])("the %s page copies this tab's session ID", async (_name, path, scope) => {
    await page.goto(origin + path);
    const { copied, stored } = await copySessionId(scope);
    expect(copied).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/);
    expect(copied).toBe(stored);
  });

  it.each([
    ["trace browser", "/index.html"],
    ["span explorer", "/span_explorer.html?api=1&data_dir=synthetic"],
    ["raw span explorer", "/span_explorer.html?trace=demo-trace.bin"],
    ["aggregated flamegraph", "/flamegraph.html?api=1&data_dir=synthetic"],
  ])("the %s page copies the ID its /api requests carry", async (_name, path) => {
    await page.goto(origin + path);
    await expect.poll(() => sentIds.length, { timeout: 15_000 }).toBeGreaterThan(0);
    const { copied } = await copySessionId();
    expect(new Set(sentIds)).toEqual(new Set([copied]));
  });

  it("stays reachable on the viewer while a failed load covers the status bar", async () => {
    await page.goto(origin + "/viewer.html?trace=/api/object?key=missing.bin");
    await page.locator(".d9-load-layer.modal .d9-drop-zone").waitFor({ timeout: 15_000 });
    const { copied, stored } = await copySessionId(".d9-load-layer");
    expect(copied).toBe(stored);
    expect(new Set(sentIds)).toEqual(new Set([copied]));
  });
});
