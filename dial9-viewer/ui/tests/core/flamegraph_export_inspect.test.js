import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { test } from "vitest";

const require = createRequire(import.meta.url);

// Regression test for #956: while Inspect is active, Export must save the
// inspected frame's butterfly (callees above the focus, callers below), not the
// whole flamegraph. Drives the real Export menu items of createFlamegraph()
// against a minimal DOM (the repo has no jsdom) and captures the download.

function makeCtx() {
  return {
    scale() {}, fillRect() {}, save() {}, restore() {}, beginPath() {},
    rect() {}, clip() {}, fillText() {}, measureText() { return { width: 0 }; },
    fillStyle: "", font: "", textBaseline: "", globalAlpha: 1,
  };
}

function makeDom() {
  const registry = {};
  const byClass = {};

  function makeEl(tag) {
    const listeners = {};
    const el = {
      tagName: tag || "div",
      _listeners: listeners,
      style: {},
      dataset: {},
      children: [],
      _className: "",
      _rect: { left: 0, top: 0, width: 1200, height: 400, right: 1200, bottom: 400 },
      classList: { add() {}, remove() {}, contains() { return false; }, toggle() {} },
      get className() { return el._className; },
      set className(v) {
        el._className = v;
        for (const cls of String(v).split(/\s+/)) {
          if (!cls) continue;
          (byClass[cls] = byClass[cls] || []).push(el);
        }
      },
      innerHTML: "",
      textContent: "",
      title: "",
      value: "",
      offsetWidth: 1200,
      offsetHeight: 400,
      clientWidth: 1200,
      clientHeight: 400,
      width: 0,
      height: 0,
      querySelector(sel) { return (registry[sel] = registry[sel] || makeEl()); },
      querySelectorAll() { return []; },
      appendChild(c) { el.children.push(c); c.parentNode = el; c.parentElement = el; return c; },
      removeChild(c) { return c; },
      insertBefore(c) { return c; },
      remove() {},
      setAttribute() {},
      removeAttribute() {},
      getAttribute() { return null; },
      contains() { return false; },
      focus() {}, select() {}, blur() {}, click() {},
      getContext() { return makeCtx(); },
      getBoundingClientRect() { return el._rect; },
      addEventListener(type, fn) { (listeners[type] = listeners[type] || []).push(fn); },
      removeEventListener(type, fn) {
        if (!listeners[type]) return;
        listeners[type] = listeners[type].filter((f) => f !== fn);
      },
      dispatchEvent(ev) {
        ev.target = ev.target || el;
        const fns = listeners[ev.type] || [];
        for (const fn of fns.slice()) fn(ev);
        return true;
      },
    };
    el.parentElement = null;
    el.parentNode = null;
    return el;
  }

  const prevDocument = global.document;
  const prevNavigatorDesc = Object.getOwnPropertyDescriptor(globalThis, "navigator");
  const prevWindow = global.window;
  const prevDpr = global.devicePixelRatio;

  const doc = makeEl();
  doc.body = makeEl();
  doc.createElement = (tag) => makeEl(tag);
  const docListeners = {};
  doc.addEventListener = (type, fn) => { (docListeners[type] = docListeners[type] || []).push(fn); };
  doc.removeEventListener = (type, fn) => {
    if (docListeners[type]) docListeners[type] = docListeners[type].filter((f) => f !== fn);
  };
  doc._listeners = docListeners;
  global.document = doc;
  Object.defineProperty(globalThis, "navigator", {
    value: { platform: "", clipboard: { writeText() { return Promise.resolve(); } } },
    configurable: true,
    writable: true,
  });
  global.window = {
    innerWidth: 1600, innerHeight: 900, open() { return null; },
    addEventListener() {}, removeEventListener() {},
  };
  global.devicePixelRatio = 1;
  global.requestAnimationFrame = (fn) => { fn(); return 0; };

  function restore() {
    global.document = prevDocument;
    if (prevNavigatorDesc) Object.defineProperty(globalThis, "navigator", prevNavigatorDesc);
    else delete globalThis.navigator;
    global.window = prevWindow;
    global.devicePixelRatio = prevDpr;
  }

  return { document: doc, registry, byClass, makeEl, restore };
}

function tree(name, count, self, children) {
  const m = new Map();
  for (const c of children || []) m.set(c.fullName || c.name, c);
  return { name, fullName: name, location: null, count, self, children: m };
}

// root -> a(10) -> mid(10) -> leaf(10 self)
// root -> b(5)  -> mid(5)  -> leaf(5 self)
function sampleTree() {
  const leafA = tree("leaf", 10, 10, []);
  const midA = tree("mid", 10, 0, [leafA]);
  const a = tree("a", 10, 0, [midA]);
  const leafB = tree("leaf", 5, 5, []);
  const midB = tree("mid", 5, 0, [leafB]);
  const b = tree("b", 5, 0, [midB]);
  return tree("", 15, 0, [a, b]);
}

// Click an Export menu item and return the downloaded {filename, content}.
async function clickExport(dom, selector) {
  const prevCreate = URL.createObjectURL;
  const prevRevoke = URL.revokeObjectURL;
  const created = [];
  let blob = null;
  URL.createObjectURL = (b) => { blob = b; return "blob:test"; };
  URL.revokeObjectURL = () => {};
  const makeAnchor = dom.document.createElement;
  dom.document.createElement = (tag) => {
    const el = makeAnchor(tag);
    if (tag === "a") created.push(el);
    return el;
  };
  try {
    const item = dom.registry[selector];
    assert.ok(item && item._listeners.click, `${selector} has a click handler`);
    for (const fn of item._listeners.click) fn({ type: "click", stopPropagation() {}, preventDefault() {} });
    assert.ok(blob, "export produced a download");
    return { filename: created[created.length - 1].download, content: await blob.text() };
  } finally {
    URL.createObjectURL = prevCreate;
    URL.revokeObjectURL = prevRevoke;
    dom.document.createElement = makeAnchor;
  }
}

// Parse the exported frames: [{sec, title, x, y, width}].
function svgFrames(svg) {
  const re = /<g(?: data-sec="(\w+)")?(?: data-name="[^"]*")?>\n<title>([^<]*)<\/title>\n<rect x="([\d.]+)" y="([\d.]+)" width="([\d.]+)"/g;
  const frames = [];
  let m;
  while ((m = re.exec(svg))) {
    frames.push({ sec: m[1] || null, title: m[2], x: +m[3], y: +m[4], width: +m[5] });
  }
  return frames;
}

function newInspectingGraph(dom) {
  const { createFlamegraph } = require("../../flamegraph.js");
  const fg = createFlamegraph(dom.makeEl());
  fg.setTreeDirect(sampleTree(), 15);
  assert.strictEqual(fg.focusInspectByKey("mid"), true, "inspect mid");
  return fg;
}

test("SVG export while inspecting saves the butterfly, not the whole graph (#956)", async () => {
  const dom = makeDom();
  try {
    newInspectingGraph(dom);
    const { filename, content } = await clickExport(dom, ".fg-export-svg");
    const frames = svgFrames(content);
    const bySec = (sec) => frames.filter((f) => f.sec === sec);

    assert.ok(!frames.some((f) => f.title.startsWith("all (")), "no whole-graph root frame");
    assert.match(content, /<text id="title"[^>]*>[^<]*\(inspect mid\)<\/text>/, "title names the focus");
    assert.match(filename, /inspect_mid\.svg$/, "filename names the focus");

    const focus = bySec("focus");
    assert.strictEqual(focus.length, 1, "one focus band");
    assert.match(focus[0].title, /^mid \(15 samples/, "focus band carries the inclusive weight");
    assert.deepStrictEqual(bySec("up").map((f) => f.title.split(" ")[0]), ["leaf"], "callees");
    assert.deepStrictEqual(bySec("down").map((f) => f.title.split(" ")[0]), ["a", "b"], "callers");

    // Laid out like the viewer: callees above the focus band, callers below.
    for (const f of bySec("up")) assert.ok(f.y < focus[0].y, "callee above focus");
    for (const f of bySec("down")) assert.ok(f.y > focus[0].y, "caller below focus");
    // Widths are relative to the focus frame's weight, as on screen.
    const a = bySec("down").find((f) => f.title.startsWith("a "));
    assert.ok(Math.abs(a.width / focus[0].width - 10 / 15) < 0.01, "caller a is 2/3 of the focus");
  } finally {
    dom.restore();
  }
});

test("folded export while inspecting saves callees and callers of the focus (#956)", async () => {
  const dom = makeDom();
  try {
    newInspectingGraph(dom);
    const { content } = await clickExport(dom, ".fg-export-folded");
    assert.strictEqual(
      content,
      "# Callees of mid\n[Callees of mid];mid;leaf 15\n\n" +
        "# Callers of mid (inverted)\n[Callers of mid (inverted)];mid;a 10\n[Callers of mid (inverted)];mid;b 5\n",
    );
  } finally {
    dom.restore();
  }
});

test("folded inspect export of a recursive frame keeps its total weight", async () => {
  // main;f (5 self) and main;f;g;f (10 self): f's inclusive weight is 15.
  const dom = makeDom();
  try {
    const { createFlamegraph } = require("../../flamegraph.js");
    const fg = createFlamegraph(dom.makeEl());
    const inner = tree("f", 10, 10, []);
    const g = tree("g", 10, 0, [inner]);
    const f = tree("f", 15, 5, [g]);
    const main = tree("main", 15, 0, [f]);
    fg.setTreeDirect(tree("", 15, 0, [main]), 15);
    assert.strictEqual(fg.focusInspectByKey("f"), true, "inspect f");
    const { content } = await clickExport(dom, ".fg-export-folded");
    const total = (section) =>
      content
        .split("\n")
        .filter((l) => l.startsWith("[" + section))
        .reduce((sum, l) => sum + Number(l.split(" ").pop()), 0);
    assert.strictEqual(total("Callees of f"), 15, "callees sum to f's weight");
    assert.strictEqual(total("Callers of f"), 15, "callers sum to f's weight");
  } finally {
    dom.restore();
  }
});

test("SVG export without inspect still saves the whole graph", async () => {
  const dom = makeDom();
  try {
    const { createFlamegraph } = require("../../flamegraph.js");
    const fg = createFlamegraph(dom.makeEl());
    fg.setTreeDirect(sampleTree(), 15);
    const { content } = await clickExport(dom, ".fg-export-svg");
    const frames = svgFrames(content);
    assert.ok(frames.some((f) => f.title === "all (15 samples, 100%)"), "whole-graph root");
    assert.ok(frames.every((f) => f.sec === null), "no butterfly sections");
  } finally {
    dom.restore();
  }
});
